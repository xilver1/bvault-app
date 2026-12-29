use std::collections::HashMap;

use axum::extract::{DefaultBodyLimit, FromRequestParts, Multipart, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tower_http::trace::TraceLayer;
use uuid::Uuid;

use bvault_jobs::{AnalysisJob, Job, JobKind, JobStatus, SoulseekDownloadJob, YtDlpIngestJob};
use bvault_meta::{Playlist, Session, Track};
use bvault_store::{ArtifactStore, RawStore};

use crate::error::{ApiResult, GatewayError};
use crate::state::AppState;
use crate::{audio, imports, marks, sessions, soulseek, soundcloud, youtube};

/// Audio uploads are large (lossless DJ files, not just mp3), so the upload
/// route opts out of axum's 2 MiB default. Other routes keep the small default.
const MAX_UPLOAD_BYTES: usize = 200 * 1024 * 1024; // 200 MiB

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(get_status))
        .route("/auth/register", post(register))
        .route("/auth/login", post(login))
        .route("/auth/logout", post(logout))
        .route(
            "/auth/youtube/cookies",
            get(youtube::get_cookies)
                .post(youtube::set_cookies)
                .delete(youtube::delete_cookies),
        )
        .route("/auth/youtube/status", get(youtube::cookie_status))
        .route(
            "/auth/soundcloud",
            get(soundcloud::status)
                .put(soundcloud::set_session)
                .delete(soundcloud::delete_session),
        )
        .route("/internal/soundcloud/session", get(soundcloud::get_session))
        .route(
            "/internal/soundcloud/expired",
            post(soundcloud::expire_session),
        )
        .route(
            "/internal/soundcloud/original-turn",
            post(soundcloud::original_turn),
        )
        .route("/soundcloud/likes", get(soundcloud::likes))
        .route("/soundcloud/playlists", get(soundcloud::playlists))
        .route("/soundcloud/playlist", get(soundcloud::playlist))
        .route("/soundcloud/search", get(soundcloud::search))
        .route("/auth/me", get(sessions::me))
        .route("/auth/sessions", get(sessions::list))
        .route("/auth/sessions/{id}", delete(sessions::revoke))
        .route("/tracks", get(list_tracks).post(register_track))
        .route("/tracks/lookup", post(lookup_tracks))
        .route("/tracks/{hash}/raw", get(audio::raw))
        .route("/tracks/{hash}/waveform", get(audio::waveform))
        .route("/tracks/{hash}/waveform/detail", get(audio::detail))
        .route("/tracks/{hash}/marks", get(marks::get).put(marks::put))
        .route("/playlists", get(list_playlists).post(create_playlist))
        .route(
            "/playlists/{id}",
            get(get_playlist)
                .patch(update_playlist)
                .delete(delete_playlist_endpoint),
        )
        .route("/playlists/{id}/hashes", get(playlist_hashes))
        .route("/playlists/{id}/tracks", get(playlist_tracks))
        .route(
            "/playlists/{id}/remove",
            post(remove_playlist_tracks_endpoint),
        )
        .route("/analyze", post(analyze))
        .route("/batches/{id}", get(batch_progress))
        .route(
            "/ingest/upload",
            post(ingest_upload).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/ingest/gdrive", post(ingest_gdrive))
        .route("/ingest/ytdlp", get(list_ytdlp).post(ingest_ytdlp))
        .route("/ingest/ytdlp/batch", post(youtube::ingest_batch))
        .route("/ingest/ytdlp/completed", get(completed_ytdlp))
        .route("/downloads", get(list_downloads))
        .route("/downloads/{id}/retry", post(retry_download))
        .route("/downloads/{id}/cancel", post(cancel_download))
        .route(
            "/soulseek/searches",
            get(soulseek::list_searches).post(soulseek::start_search),
        )
        .route("/soulseek/searches/{id}", get(soulseek::get_search))
        .route(
            "/soulseek/searches/{id}/downloads",
            post(soulseek::download),
        )
        .route("/search", get(youtube::search))
        .route("/ytdlp/playlist", get(youtube::playlist))
        .route("/ytdlp/my-playlists", get(youtube::my_playlists))
        .route("/spotify/playlist", get(youtube::spotify_playlist))
        .route("/imports", get(imports::list).post(imports::start))
        .route("/imports/{id}", get(imports::view))
        .route("/imports/{id}/tracks/{position}", get(imports::options))
        .route("/imports/{id}/plan", post(imports::plan))
        .route("/jobs/{id}", get(get_job))
        .route("/internal/jobs/{id}", post(report_job))
        .route("/internal/jobs/claim", post(claim_job))
        // Outermost: one server span per request, adopting the caller's
        // `traceparent` when there is one. Sitting outside the router is what
        // makes axum's matched route available, so spans are named
        // `GET /playlists/{id}` rather than one name per playlist id.
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(bvault_telemetry::http::OtelMakeSpan)
                .on_response(bvault_telemetry::http::OtelOnResponse),
        )
        .with_state(state)
}

/// Bumped when a client must change to keep working, not when something is added.
const API_VERSION: u32 = 1;

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok", "api_version": API_VERSION }))
}

#[derive(Serialize)]
struct QueueStatus {
    kind: JobKind,
    status: JobStatus,
    count: i64,
}

#[derive(Serialize)]
struct StatusResponse {
    jobs: Vec<QueueStatus>,
}

async fn get_status(
    _user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<StatusResponse>> {
    let mut jobs = Vec::new();

    let analysis_counts = st.queue.counts(JobKind::Analysis).await?;
    for (status, count) in analysis_counts {
        jobs.push(QueueStatus {
            kind: JobKind::Analysis,
            status,
            count,
        });
    }

    let ytdlp_counts = st.queue.counts(JobKind::YtDlpIngest).await?;
    for (status, count) in ytdlp_counts {
        jobs.push(QueueStatus {
            kind: JobKind::YtDlpIngest,
            status,
            count,
        });
    }

    Ok(Json(StatusResponse { jobs }))
}

// ---- auth extractor & handlers ------------------------------------------

pub struct AuthUser {
    pub id: Uuid,
    /// Null for another service acting for the user, which has no session.
    pub session: Option<Session>,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = GatewayError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(internal_key) = &state.config.internal_api_key {
            if let Some(req_key) = parts
                .headers
                .get("x-internal-key")
                .and_then(|v| v.to_str().ok())
            {
                if req_key == internal_key {
                    if let Some(user_id_str) =
                        parts.headers.get("x-user-id").and_then(|v| v.to_str().ok())
                    {
                        if let Ok(id) = Uuid::parse_str(user_id_str) {
                            return Ok(AuthUser { id, session: None });
                        }
                    }
                }
            }
        }

        let auth_header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|val| val.to_str().ok())
            .ok_or(GatewayError::Unauthorized)?;

        let token = auth_header
            .strip_prefix("Bearer ")
            .ok_or(GatewayError::Unauthorized)?;

        let token_hash = bvault_auth::hash_token(token);
        let session = state
            .meta
            .lookup_session(&token_hash, state.config.session_ttl)
            .await?
            .ok_or(GatewayError::Unauthorized)?;

        Ok(AuthUser {
            id: session.user_id,
            session: Some(session),
        })
    }
}

pub struct InternalAuth;

impl FromRequestParts<AppState> for InternalAuth {
    type Rejection = GatewayError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(internal_key) = &state.config.internal_api_key {
            if let Some(req_key) = parts
                .headers
                .get("x-internal-key")
                .and_then(|v| v.to_str().ok())
            {
                if req_key == internal_key {
                    return Ok(InternalAuth);
                }
            }
        }
        Err(GatewayError::Unauthorized)
    }
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
    /// How the user will recognise this session in their list of devices.
    #[serde(default)]
    device_name: Option<String>,
}

impl Credentials {
    /// Trimmed and capped, since it is shown back as is.
    fn device(&self) -> Option<String> {
        let name: String = self
            .device_name
            .as_deref()?
            .trim()
            .chars()
            .take(80)
            .collect();
        (!name.is_empty()).then_some(name)
    }
}

#[derive(Serialize)]
struct SessionResponse {
    token: String,
    user_id: Uuid,
    expires_at: DateTime<Utc>,
}

const TIMING_DUMMY_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$uYzlrDGz7giqFQFQGB9H7g$8IO5Da+3v+dqlvrzr/W70Oc9VNNVdLgLs68JOzkC7o8";

async fn register(
    State(st): State<AppState>,
    Json(c): Json<Credentials>,
) -> ApiResult<Json<SessionResponse>> {
    let username = c.username.trim();
    if username.is_empty() || c.password.len() < 8 {
        return Err(GatewayError::BadRequest(
            "username is required and password must be at least 8 characters".into(),
        ));
    }
    let hash = bvault_auth::hash_password(&c.password)
        .map_err(|e| GatewayError::Internal(e.to_string()))?;
    let user_id = st.meta.create_user(username, &hash).await?;
    Ok(Json(issue_session(&st, user_id, c.device()).await?))
}

async fn login(
    State(st): State<AppState>,
    Json(c): Json<Credentials>,
) -> ApiResult<Json<SessionResponse>> {
    let user_id = match st.meta.find_credentials(&c.username).await? {
        Some((id, hash)) if bvault_auth::verify_password(&c.password, &hash) => id,
        Some(_) => return Err(GatewayError::Unauthorized),
        None => {
            let _ = bvault_auth::verify_password(&c.password, TIMING_DUMMY_HASH);
            return Err(GatewayError::Unauthorized);
        }
    };
    Ok(Json(issue_session(&st, user_id, c.device()).await?))
}

async fn logout(State(st): State<AppState>, headers: HeaderMap) -> ApiResult<StatusCode> {
    if let Some(token) = bearer_token(&headers) {
        st.meta
            .delete_session(&bvault_auth::hash_token(token))
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn issue_session(
    st: &AppState,
    user_id: Uuid,
    device: Option<String>,
) -> ApiResult<SessionResponse> {
    let token = bvault_auth::generate_token();
    let ttl = chrono::Duration::from_std(st.config.session_ttl)
        .unwrap_or_else(|_| chrono::Duration::days(30));
    let expires_at = Utc::now() + ttl;
    st.meta
        .create_session(
            &bvault_auth::hash_token(&token),
            user_id,
            expires_at,
            device.as_deref(),
        )
        .await?;
    Ok(SessionResponse {
        token,
        user_id,
        expires_at,
    })
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

// ---- library ------------------------------------------------------------

#[derive(Deserialize)]
struct Pagination {
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
    /// Optional case-insensitive title substring filter (library search).
    #[serde(default)]
    q: Option<String>,
}
fn default_limit() -> i64 {
    100
}

/// Enriched track row for the library and playlist listings: DB display metadata
/// plus, when a track has been analyzed, duration/bpm/bitrate/size read from the
/// artifact store's `analysis.json` (store presence = truth). `size_bytes` still
/// resolves for un-analyzed tracks by stat-ing the raw file. Artist is
/// intentionally dropped — for yt-dlp ingests it's the uploading channel, not the
/// artist, and there is no reliable rule to recover it from the title.
#[derive(Clone, Serialize)]
struct TrackView {
    hash: String,
    title: Option<String>,
    added_at: DateTime<Utc>,
    duration_secs: Option<f64>,
    bpm: Option<f64>,
    bitrate: Option<u32>,
    size_bytes: Option<u64>,
    /// Lowercase file extension, e.g. `mp3`.
    format: Option<String>,
    analysis_status: AnalysisStatus,
    /// What the sound is really worth and what the file says, as the analysis
    /// measured them (`bvault_core::Quality`). None in analyses made before.
    quality: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum AnalysisStatus {
    Analyzed,
    Pending,
    Running,
    Failed,
}

impl AnalysisStatus {
    /// The artifact store decides "analyzed"; the queue only explains why a
    /// track isn't. A job that is `failed` will be retried, so to the user it is
    /// still pending — only `dead` is a failure. No job at all, or a succeeded
    /// one whose artifacts are gone, means the analysis has yet to happen.
    fn derive(has_artifacts: bool, latest_job: Option<JobStatus>) -> Self {
        match latest_job {
            _ if has_artifacts => Self::Analyzed,
            Some(JobStatus::Running) => Self::Running,
            Some(JobStatus::Dead) => Self::Failed,
            Some(JobStatus::Pending | JobStatus::Failed | JobStatus::Succeeded) | None => {
                Self::Pending
            }
        }
    }
}

/// The few fields we read out of `analysis.json`. serde ignores the rest, so the
/// gateway needn't depend on the full analysis/core crate to read a summary.
#[derive(Deserialize)]
struct AnalysisSummary {
    duration_secs: f64,
    bpm: f64,
    file_size: u64,
    #[serde(default)]
    quality: Option<serde_json::Value>,
}

impl AnalysisSummary {
    /// Average kbps of the file. Not the analysis' own `bitrate`: that one is the
    /// rate of the decoded PCM (1411 for any 44.1 kHz stereo mp3).
    fn bitrate(&self, format: Option<&str>) -> Option<u32> {
        if self.duration_secs <= 0.0 {
            return None;
        }
        let kbps = (self.file_size as f64 * 8.0 / self.duration_secs / 1000.0).round() as u32;
        // Embedded artwork counts as size, so a 320 mp3 can come out above what
        // the format allows.
        Some(if format == Some("mp3") {
            kbps.min(320)
        } else {
            kbps
        })
    }
}

async fn list_tracks(
    user: AuthUser,
    State(st): State<AppState>,
    Query(p): Query<Pagination>,
) -> ApiResult<Json<Vec<TrackView>>> {
    // Postgres rejects negative values, which would surface as a 500. There is
    // no upper bound on purpose: the CLI asks for the whole library at once.
    if p.limit < 1 || p.offset < 0 {
        return Err(GatewayError::BadRequest(
            "limit must be at least 1 and offset at least 0".into(),
        ));
    }
    let q = p.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let tracks = st.meta.list_tracks(user.id, p.limit, p.offset, q).await?;
    Ok(Json(track_views(&st, user.id, tracks).await?))
}

#[derive(Deserialize)]
struct LookupRequest {
    hashes: Vec<String>,
}

const MAX_LOOKUP: usize = 5_000;

/// What a client knows only by hash, such as the files on a USB stick. Hashes
/// that aren't in the user's library are left out, whoever else may have them.
async fn lookup_tracks(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<LookupRequest>,
) -> ApiResult<Json<Vec<TrackView>>> {
    if req.hashes.len() > MAX_LOOKUP {
        return Err(GatewayError::BadRequest(format!(
            "at most {MAX_LOOKUP} hashes"
        )));
    }
    let tracks = st.meta.tracks_by_hash(user.id, &req.hashes).await?;
    Ok(Json(track_views(&st, user.id, tracks).await?))
}

/// Queue the analysis of a track, unless it has one from the analyzer in use. True if
/// it was needed. The old one, if any, stays in use until then.
pub async fn request_analysis(
    st: &AppState,
    hash: &str,
    raw_location: &str,
    fallback_title: Option<String>,
) -> ApiResult<bool> {
    if st.artifacts.is_current(hash) {
        return Ok(false);
    }
    let payload = AnalysisJob {
        hash: hash.to_string(),
        raw_location: raw_location.to_string(),
        fallback_title,
    };
    st.queue
        .enqueue(
            JobKind::Analysis,
            hash,
            &payload,
            st.config.analysis_max_attempts,
        )
        .await?;
    Ok(true)
}

/// Enrich library rows with what the artifact store and the job queue know.
/// Costs two queries and one trip to the blocking pool however many tracks there are.
async fn track_views(
    st: &AppState,
    user_id: Uuid,
    tracks: Vec<Track>,
) -> ApiResult<Vec<TrackView>> {
    let hashes: Vec<String> = tracks.iter().map(|t| t.hash.clone()).collect();
    let jobs = st.queue.latest_statuses(JobKind::Analysis, &hashes).await?;
    let marked = st.meta.marks_by_hash(user_id, &hashes).await?;

    let artifacts = st.artifacts.clone();
    let raw = st.raw.clone();
    tokio::task::spawn_blocking(move || {
        tracks
            .into_iter()
            .map(|t| {
                let latest_job = jobs.get(&t.hash).copied();
                let corrected = marked.get(&t.hash).and_then(|m| m.grid).map(|g| g.bpm);
                let mut view = track_view(&artifacts, &raw, t, latest_job);
                view.bpm = corrected.or(view.bpm);
                view
            })
            .collect()
    })
    .await
    .map_err(|e| GatewayError::Internal(e.to_string()))
}

/// Blocking: reads the artifact store and may stat the raw file.
fn track_view(
    artifacts: &ArtifactStore,
    raw: &RawStore,
    track: Track,
    latest_job: Option<JobStatus>,
) -> TrackView {
    let analyzed = artifacts.exists(&track.hash);
    let summary = analyzed
        .then(|| artifacts.get(&track.hash, "analysis.json").ok())
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<AnalysisSummary>(&bytes).ok());
    let size_bytes = match &summary {
        Some(s) => Some(s.file_size),
        None => raw
            .resolve(&track.raw_location)
            .and_then(|path| Ok(std::fs::metadata(path)?.len()))
            .ok(),
    };

    let format = std::path::Path::new(&track.raw_location)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    TrackView {
        analysis_status: AnalysisStatus::derive(analyzed, latest_job),
        hash: track.hash,
        title: track.title,
        added_at: track.added_at,
        duration_secs: summary.as_ref().map(|s| s.duration_secs),
        bpm: summary.as_ref().map(|s| s.bpm),
        bitrate: summary.as_ref().and_then(|s| s.bitrate(format.as_deref())),
        quality: summary.as_ref().and_then(|s| s.quality.clone()),
        size_bytes,
        format,
    }
}

#[derive(Deserialize)]
struct RegisterTrack {
    hash: String,
    raw_location: String,
    title: Option<String>,
    artist: Option<String>,
}

async fn register_track(
    user: AuthUser,
    State(st): State<AppState>,
    Json(t): Json<RegisterTrack>,
) -> ApiResult<Json<serde_json::Value>> {
    st.meta
        .upsert_track(
            user.id,
            &t.hash,
            &t.raw_location,
            t.title.as_deref(),
            t.artist.as_deref(),
        )
        .await?;
    Ok(Json(serde_json::json!({ "hash": t.hash })))
}

// ---- playlists ----------------------------------------------------------

#[derive(Deserialize)]
struct CreatePlaylist {
    name: String,
    description: Option<String>,
    #[serde(default)]
    hashes: Vec<String>,
}

#[derive(Serialize)]
struct CreatedId {
    id: Uuid,
}

async fn create_playlist(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<CreatePlaylist>,
) -> ApiResult<Json<CreatedId>> {
    if req.name.trim().is_empty() {
        return Err(GatewayError::BadRequest("playlist name is required".into()));
    }
    let id = st
        .meta
        .create_playlist(user.id, &req.name, req.description.as_deref(), &req.hashes)
        .await?;
    Ok(Json(CreatedId { id }))
}

async fn list_playlists(
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<Vec<Playlist>>> {
    Ok(Json(st.meta.list_playlists(user.id).await?))
}

async fn get_playlist(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Playlist>> {
    st.meta
        .get_playlist(user.id, id)
        .await?
        .map(Json)
        .ok_or(GatewayError::NotFound)
}

async fn playlist_hashes(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Vec<String>>> {
    Ok(Json(st.meta.playlist_hashes(user.id, id).await?))
}

/// Members with full metadata, so a client needn't fetch each track.
async fn playlist_tracks(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Vec<TrackView>>> {
    // Tells "empty" apart from "not yours", which the member query alone can't.
    st.meta
        .get_playlist(user.id, id)
        .await?
        .ok_or(GatewayError::NotFound)?;
    let tracks = st.meta.playlist_tracks(user.id, id).await?;
    Ok(Json(track_views(&st, user.id, tracks).await?))
}

#[derive(Deserialize)]
struct PlaylistPatch {
    name: Option<String>,
    /// Outer `None`: field absent, leave it. `Some(None)`: explicit null, clear it.
    #[serde(default, deserialize_with = "present")]
    description: Option<Option<String>>,
}

/// Wraps whatever was sent in `Some`, so an explicit `null` differs from a
/// missing field (which takes the `None` default instead).
fn present<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

async fn update_playlist(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
    Json(req): Json<PlaylistPatch>,
) -> ApiResult<Json<Playlist>> {
    let name = req.name.as_deref().map(str::trim);
    if name == Some("") {
        return Err(GatewayError::BadRequest("playlist name is required".into()));
    }
    if name.is_none() && req.description.is_none() {
        return Err(GatewayError::BadRequest("nothing to update".into()));
    }
    let description = req.description.as_ref().map(Option::as_deref);
    st.meta
        .update_playlist(user.id, id, name, description)
        .await?
        .map(Json)
        .ok_or(GatewayError::NotFound)
}

async fn delete_playlist_endpoint(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    st.meta.delete_playlist(user.id, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct RemoveTracksRequest {
    hashes: Vec<String>,
}

async fn remove_playlist_tracks_endpoint(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
    Json(req): Json<RemoveTracksRequest>,
) -> ApiResult<StatusCode> {
    st.meta
        .remove_playlist_tracks(user.id, id, &req.hashes)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- analyze + progress -------------------------------------------------

#[derive(Deserialize)]
struct AnalyzeRequest {
    playlist_ids: Vec<Uuid>,
    name: Option<String>,
}

#[derive(Serialize)]
struct AnalyzeResponse {
    batch_id: Uuid,
    total: usize,
    enqueued: usize,
}

async fn analyze(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<AnalyzeRequest>,
) -> ApiResult<Json<AnalyzeResponse>> {
    if req.playlist_ids.is_empty() {
        return Err(GatewayError::BadRequest("no playlists selected".into()));
    }

    let tracks = st.meta.resolve_hashes(user.id, &req.playlist_ids).await?;
    let all_hashes: Vec<String> = tracks.iter().map(|(h, _)| h.clone()).collect();

    let batch_id = st
        .meta
        .create_batch(user.id, req.name.as_deref(), &all_hashes)
        .await?;

    let mut enqueued = 0usize;
    for (hash, raw_location) in tracks {
        if request_analysis(&st, &hash, &raw_location, None).await? {
            enqueued += 1;
        }
    }

    Ok(Json(AnalyzeResponse {
        batch_id,
        total: all_hashes.len(),
        enqueued,
    }))
}

#[derive(Serialize)]
struct BatchProgress {
    id: Uuid,
    name: Option<String>,
    total: i64,
    done: i64,
    failed: i64,
    complete: bool,
}

async fn batch_progress(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<BatchProgress>> {
    let batch = st
        .meta
        .get_batch(user.id, id)
        .await?
        .ok_or(GatewayError::NotFound)?;

    let total = batch.hashes.len() as i64;

    let artifacts = st.artifacts.clone();
    let hashes = batch.hashes.clone();
    let done = tokio::task::spawn_blocking(move || {
        hashes
            .iter()
            .filter(|h| artifacts.exists(h.as_str()))
            .count() as i64
    })
    .await
    .map_err(|e| GatewayError::Internal(e.to_string()))?;

    let failed = st
        .queue
        .count_dead(JobKind::Analysis, &batch.hashes)
        .await?;

    Ok(Json(BatchProgress {
        id,
        name: batch.name,
        total,
        done,
        failed,
        complete: done + failed >= total,
    }))
}

// ---- ingestion -----------------------------------------------------------

#[derive(Serialize)]
struct IngestResult {
    hash: String,
    raw_location: String,
    title: Option<String>,
    artist: Option<String>,
}

/// Direct binary/multipart audio upload endpoint.
async fn ingest_upload(
    user: AuthUser,
    State(st): State<AppState>,
    mut multipart: Multipart,
) -> ApiResult<Json<IngestResult>> {
    let mut file_path: Option<std::path::PathBuf> = None;
    let mut file_name: Option<String> = None;
    let mut title_override: Option<String> = None;
    let mut artist_override: Option<String> = None;
    let mut final_hash: Option<String> = None;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| GatewayError::BadRequest(e.to_string()))?
    {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" || name == "audio" {
            file_name = field.file_name().map(std::string::ToString::to_string);

            let temp_dir = std::env::temp_dir();
            let tmp_path = temp_dir.join(Uuid::new_v4().to_string());
            let mut file = tokio::fs::File::create(&tmp_path)
                .await
                .map_err(|e| GatewayError::Internal(e.to_string()))?;
            let mut hasher = bvault_hash::ContentHasher::new();

            use tokio::io::AsyncWriteExt;
            while let Some(chunk) = field
                .chunk()
                .await
                .map_err(|e| GatewayError::BadRequest(e.to_string()))?
            {
                hasher.update(&chunk);
                file.write_all(&chunk)
                    .await
                    .map_err(|e| GatewayError::Internal(e.to_string()))?;
            }

            file_path = Some(tmp_path);
            final_hash = Some(bvault_hash::hash_hex(hasher.finalize()));
        } else if name == "title" {
            if let Ok(text) = field.text().await {
                title_override = Some(text);
            }
        } else if name == "artist" {
            if let Ok(text) = field.text().await {
                artist_override = Some(text);
            }
        }
    }

    let tmp_path =
        file_path.ok_or_else(|| GatewayError::BadRequest("missing audio file payload".into()))?;
    let hash = final_hash.unwrap();
    let ext = file_name
        .as_deref()
        .and_then(|n| std::path::Path::new(n).extension())
        .and_then(|e| e.to_str())
        .unwrap_or("mp3");

    let raw_store = st.raw.clone();
    let hash_clone = hash.clone();
    let ext_string = ext.to_string();
    let raw_location = tokio::task::spawn_blocking(move || {
        raw_store.store_from_temp(tmp_path, &hash_clone, &ext_string)
    })
    .await
    .map_err(|e| GatewayError::Internal(e.to_string()))?
    .map_err(|e| GatewayError::Internal(e.to_string()))?;

    let fallback_title = file_name.as_deref().map(|n| {
        std::path::Path::new(n)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string()
    });

    let final_title = title_override.or(fallback_title);
    let final_artist = artist_override;

    st.meta
        .upsert_track(
            user.id,
            &hash,
            &raw_location,
            final_title.as_deref(),
            final_artist.as_deref(),
        )
        .await?;

    let _ = request_analysis(&st, &hash, &raw_location, final_title.clone()).await;

    Ok(Json(IngestResult {
        hash,
        raw_location,
        title: final_title,
        artist: final_artist,
    }))
}

#[derive(Deserialize)]
struct GDriveIngestRequest {
    access_token: String,
    folder_id: String,
}

#[derive(Serialize)]
struct GDriveIngestResponse {
    imported_count: usize,
    tracks: Vec<IngestResult>,
}

#[derive(Deserialize)]
struct GDriveFileList {
    files: Option<Vec<GDriveFile>>,
}

#[derive(Deserialize)]
struct GDriveFile {
    id: String,
    name: String,
    #[serde(rename = "mimeType")]
    mime_type: Option<String>,
}

/// Google Drive folder import handler.
async fn ingest_gdrive(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<GDriveIngestRequest>,
) -> ApiResult<Json<GDriveIngestResponse>> {
    let q = format!("'{}' in parents and trashed = false", req.folder_id);

    let list_res: GDriveFileList = st
        .http
        .get("https://www.googleapis.com/drive/v3/files")
        .bearer_auth(&req.access_token)
        .query(&[
            ("q", q),
            ("fields", "files(id, name, mimeType)".to_string()),
        ])
        .send()
        .await
        .map_err(|e| GatewayError::Internal(format!("gdrive list error: {e}")))?
        .json()
        .await
        .map_err(|e| GatewayError::Internal(format!("gdrive parse error: {e}")))?;

    let files = list_res.files.unwrap_or_default();
    let mut imported = Vec::new();

    for file in files {
        let is_audio = file
            .mime_type
            .as_deref()
            .map(|m| m.starts_with("audio/") || m == "application/octet-stream")
            .unwrap_or(true);
        if !is_audio {
            continue;
        }

        let mut download_url = format!(
            "https://www.googleapis.com/drive/v3/files/{}?alt=media",
            file.id
        );
        let mut bytes_res = st
            .http
            .get(&download_url)
            .bearer_auth(&req.access_token)
            .send()
            .await;

        let mut redirects = 0;
        while let Ok(r) = &bytes_res {
            if r.status().is_redirection() && redirects < 5 {
                if let Some(loc) = r.headers().get(axum::http::header::LOCATION) {
                    if let Ok(loc_str) = loc.to_str() {
                        download_url = loc_str.to_string();
                        bytes_res = st
                            .http
                            .get(&download_url)
                            .bearer_auth(&req.access_token)
                            .send()
                            .await;
                        redirects += 1;
                        continue;
                    }
                }
            }
            break;
        }

        let mut bytes_stream = match bytes_res {
            Ok(resp) if resp.status().is_success() => resp,
            _ => continue,
        };

        let temp_dir = std::env::temp_dir();
        let tmp_path = temp_dir.join(Uuid::new_v4().to_string());

        let mut hasher = bvault_hash::ContentHasher::new();
        let mut f = tokio::fs::File::create(&tmp_path)
            .await
            .map_err(|e| GatewayError::Internal(e.to_string()))?;
        use tokio::io::AsyncWriteExt;

        while let Ok(Some(chunk)) = bytes_stream.chunk().await {
            hasher.update(&chunk);
            f.write_all(&chunk)
                .await
                .map_err(|e| GatewayError::Internal(e.to_string()))?;
        }

        let hash = bvault_hash::hash_hex(hasher.finalize());
        let ext = std::path::Path::new(&file.name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp3");

        let raw_store = st.raw.clone();
        let hash_clone = hash.clone();
        let ext_string = ext.to_string();

        let raw_location_res = tokio::task::spawn_blocking(move || {
            raw_store.store_from_temp(tmp_path, &hash_clone, &ext_string)
        })
        .await
        .map_err(|e| GatewayError::Internal(e.to_string()))?;

        if let Ok(raw_location) = raw_location_res {
            let title = std::path::Path::new(&file.name)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string());
            let _ = st
                .meta
                .upsert_track(user.id, &hash, &raw_location, title.as_deref(), None)
                .await;

            let _ = request_analysis(&st, &hash, &raw_location, title.clone()).await;

            imported.push(IngestResult {
                hash,
                raw_location,
                title,
                artist: None,
            });
        }
    }

    Ok(Json(GDriveIngestResponse {
        imported_count: imported.len(),
        tracks: imported,
    }))
}

#[derive(Deserialize)]
struct YtDlpIngestRequest {
    url: String,
    /// Shown in the download list until the track exists.
    #[serde(default)]
    title: Option<String>,
    /// The user's playlists the track joins once downloaded.
    #[serde(default)]
    playlist_ids: Vec<Uuid>,
}

#[derive(Serialize)]
struct YtDlpIngestResponse {
    job_id: i64,
    status: String,
}

/// Trigger yt-dlp microservice audio extraction and ingestion.
async fn ingest_ytdlp(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<YtDlpIngestRequest>,
) -> ApiResult<Json<YtDlpIngestResponse>> {
    let _service_url = st.config.yt_dlp_service_url.as_deref().ok_or_else(|| {
        GatewayError::BadRequest("yt-dlp ingestion service is not configured".into())
    })?;
    if !youtube::downloadable(&req.url) {
        return Err(GatewayError::BadRequest(
            "only YouTube and SoundCloud tracks can be downloaded".into(),
        ));
    }

    for id in &req.playlist_ids {
        st.meta
            .get_playlist(user.id, *id)
            .await?
            .ok_or(GatewayError::NotFound)?;
    }

    // Record the run so the CLI can poll it. dedup on (user, url) collapses a
    // repeat request while one is in flight into the same job (no double download).
    let dedup_key = format!("{}:{}", user.id, req.url);
    let payload = YtDlpIngestJob {
        url: req.url.clone(),
        user_id: user.id.to_string(),
        title: req.title,
        wanted: None,
    };
    let job_id = st
        .queue
        .enqueue(JobKind::YtDlpIngest, &dedup_key, &payload, 1)
        .await?;

    if !req.playlist_ids.is_empty() {
        youtube::file_when_done(&st, user.id, job_id, &req.playlist_ids).await?;
    }

    Ok(Json(YtDlpIngestResponse {
        job_id,
        status: "accepted".into(),
    }))
}

#[derive(Deserialize)]
struct DownloadsQuery {
    #[serde(default = "default_limit")]
    limit: i64,
}

/// One download, from request to analyzed track: a client following its downloads
/// needs nothing else.
#[derive(Serialize)]
struct DownloadView {
    job_id: i64,
    source: &'static str,
    /// For the sources that have one.
    url: Option<String>,
    /// As named by whoever asked for it; `track` has the real one.
    title: Option<String>,
    status: JobStatus,
    error: Option<String>,
    /// The result. Null until it succeeds, and for downloads older than the
    /// column that records it.
    track: Option<TrackView>,
    playlists: Vec<PlaylistRef>,
    created_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
    /// A Soulseek file nobody has sent yet: when it is asked for again.
    waiting_until: Option<DateTime<Utc>>,
    /// Times it has been tried.
    attempts: i32,
    /// The Spotify import it was chosen in, where another option can be chosen.
    import: Option<imports::ImportRef>,
}

#[derive(Serialize)]
struct PlaylistRef {
    id: Uuid,
    name: String,
}

/// The user's yt-dlp downloads, whichever client asked for them.
async fn list_ytdlp(
    user: AuthUser,
    State(st): State<AppState>,
    Query(query): Query<DownloadsQuery>,
) -> ApiResult<Json<Vec<DownloadView>>> {
    downloads(&st, &user, &[JobKind::YtDlpIngest], query.limit).await
}

const DOWNLOADS: [JobKind; 2] = [JobKind::YtDlpIngest, JobKind::SoulseekDownload];

/// The user's downloads from every source.
async fn list_downloads(
    user: AuthUser,
    State(st): State<AppState>,
    Query(query): Query<DownloadsQuery>,
) -> ApiResult<Json<Vec<DownloadView>>> {
    downloads(&st, &user, &DOWNLOADS, query.limit).await
}

async fn downloads(
    st: &AppState,
    user: &AuthUser,
    kinds: &[JobKind],
    limit: i64,
) -> ApiResult<Json<Vec<DownloadView>>> {
    if limit < 1 {
        return Err(GatewayError::BadRequest("limit must be positive".into()));
    }
    let jobs = st
        .queue
        .recent_of_user(kinds, &user.id.to_string(), limit)
        .await?;

    let ids: Vec<i64> = jobs.iter().map(|j| j.id).collect();
    let waiting = st.queue.waiting_until(&ids).await?;
    let mut chosen_in = imports::of_downloads(st, user, &ids).await?;
    let mut playlists: HashMap<i64, Vec<PlaylistRef>> = HashMap::new();
    for (job_id, id, name) in st.meta.job_playlists(user.id, &ids).await? {
        playlists
            .entry(job_id)
            .or_default()
            .push(PlaylistRef { id, name });
    }

    let hashes: Vec<String> = jobs
        .iter()
        .filter_map(|j| produced_hash(j).map(str::to_string))
        .collect();
    let tracks = st.meta.tracks_by_hash(user.id, &hashes).await?;
    let tracks: HashMap<String, TrackView> = track_views(st, user.id, tracks)
        .await?
        .into_iter()
        .map(|t| (t.hash.clone(), t))
        .collect();

    let downloads = jobs
        .into_iter()
        .map(|job| {
            let (source, url, title) = if job.kind == JobKind::SoulseekDownload {
                let asked: SoulseekDownloadJob = payload_of(&job)?;
                let title = match asked.named {
                    Some(named) => match named.artist {
                        Some(artist) => format!("{artist} - {}", named.title),
                        None => named.title,
                    },
                    None => asked.track.display_title(),
                };
                ("soulseek", None, Some(title))
            } else {
                let asked: YtDlpIngestJob = payload_of(&job)?;
                let source = if soundcloud::is_track(&asked.url) {
                    "soundcloud"
                } else {
                    "youtube"
                };
                (source, Some(asked.url), asked.title)
            };
            Ok(DownloadView {
                job_id: job.id,
                source,
                url,
                title,
                status: job.status,
                // Two URLs may have led to the same audio, hence the clone.
                track: produced_hash(&job).and_then(|h| tracks.get(h).cloned()),
                playlists: playlists.remove(&job.id).unwrap_or_default(),
                created_at: job.created_at,
                finished_at: job.finished_at,
                waiting_until: waiting.get(&job.id).copied(),
                attempts: job.attempts,
                import: chosen_in.remove(&job.id),
                error: job.last_error,
            })
        })
        .collect::<ApiResult<_>>()?;
    Ok(Json(downloads))
}

/// Ask again for what a failed download was after, for the same playlists.
async fn retry_download(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<YtDlpIngestResponse>> {
    let job = st
        .queue
        .get(id)
        .await?
        .filter(|job| DOWNLOADS.contains(&job.kind) && job_owned_by(job, &user))
        .ok_or(GatewayError::NotFound)?;
    if job.status != JobStatus::Dead {
        return Err(GatewayError::BadRequest(
            "only a failed download can be retried".into(),
        ));
    }
    let playlists: Vec<Uuid> = st
        .meta
        .job_playlists(user.id, &[id])
        .await?
        .into_iter()
        .map(|(_, playlist, _)| playlist)
        .collect();
    let job_id = st
        .queue
        .enqueue(job.kind, &job.dedup_key, &job.payload.0, job.max_attempts)
        .await?;
    if !playlists.is_empty() {
        youtube::file_when_done(&st, user.id, job_id, &playlists).await?;
    }
    Ok(Json(YtDlpIngestResponse {
        job_id,
        status: "accepted".into(),
    }))
}

/// Stop a download that hasn't started, such as one waiting for a Soulseek user.
async fn cancel_download(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let job = st
        .queue
        .get(id)
        .await?
        .filter(|job| DOWNLOADS.contains(&job.kind) && job_owned_by(job, &user))
        .ok_or(GatewayError::NotFound)?;
    if job.status != JobStatus::Pending {
        return Err(GatewayError::BadRequest(
            "only a download that hasn't started can be cancelled".into(),
        ));
    }
    st.queue.mark_dead(id, CANCELLED).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The error of a cancelled download; clients tell it by this first word.
pub(crate) const CANCELLED: &str = "cancelled";

/// Content hash of the track a succeeded download left in the library.
pub(crate) fn produced_hash(job: &Job) -> Option<&str> {
    job.result.as_ref()?.0.get("hash")?.as_str()
}

/// URLs this user has already ingested via yt-dlp (jobs in terminal `succeeded`
/// state). The CLI diffs a playlist against this so a resumed run only submits
/// tracks that never finished — without it, job dedup is in-flight only, so a
/// re-run re-downloads and re-transcodes everything already done.
async fn completed_ytdlp(
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<Vec<String>>> {
    let prefix = format!("{}:", user.id);
    let keys = st
        .queue
        .completed_keys(JobKind::YtDlpIngest, &prefix)
        .await?;
    let urls = keys
        .into_iter()
        .filter_map(|k| k.strip_prefix(&prefix).map(str::to_string))
        .collect();
    Ok(Json(urls))
}

#[derive(Serialize)]
struct JobStatusResponse {
    status: JobStatus,
    error: Option<String>,
}

/// Poll one ingest job's terminal state. Scoped to the owner via the payload's
/// user_id (yt-dlp jobs carry it); anything else 404s.
async fn get_job(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<JobStatusResponse>> {
    let job = st.queue.get(id).await?.ok_or(GatewayError::NotFound)?;
    if !job_owned_by(&job, &user) {
        return Err(GatewayError::NotFound); // 404 not 403, to avoid id enumeration
    }
    Ok(Json(JobStatusResponse {
        status: job.status,
        error: job.last_error,
    }))
}

#[derive(Deserialize)]
struct JobReport {
    ok: bool,
    error: Option<String>,
    /// What a successful job produced: `{"hash": "..."}`.
    #[serde(default)]
    result: Option<serde_json::Value>,
}

/// Internal callback from the yt-dlp service to flip a job terminal. Auth rides
/// the same internal-key path as AuthUser; ownership is re-checked so a stray
/// token can only touch its own jobs.
async fn report_job(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Json(r): Json<JobReport>,
) -> ApiResult<StatusCode> {
    let job = st.queue.get(id).await?.ok_or(GatewayError::NotFound)?;
    if !job_owned_by(&job, &user) {
        return Err(GatewayError::NotFound);
    }
    if r.ok {
        match r.result {
            Some(result) => {
                // In this order: see the matching half in youtube::file_when_done.
                st.queue.complete_with(id, &result).await?;
                if let Some(hash) = result.get("hash").and_then(|h| h.as_str()) {
                    st.meta.file_job_track(user.id, id, hash).await?;
                }
            }
            None => st.queue.complete(id).await?,
        }
    } else {
        let error = r.error.as_deref().unwrap_or("download failed");
        st.queue.mark_dead(id, error).await?;
        if youtube::rejects_cookies(error) {
            st.meta.mark_youtube_cookies(user.id, true).await?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn payload_of<T: for<'de> Deserialize<'de>>(job: &Job) -> ApiResult<T> {
    job.payload_as()
        .map_err(|e| GatewayError::Internal(format!("job {}: {e}", job.id)))
}

pub(crate) fn job_owned_by(job: &Job, user: &AuthUser) -> bool {
    job.payload.0.get("user_id").and_then(|v| v.as_str()) == Some(user.id.to_string().as_str())
}

#[derive(Deserialize)]
struct ClaimRequest {
    kind: JobKind,
    lease_secs: u64,
}

#[derive(Serialize)]
struct ClaimResponse {
    id: i64,
    payload: serde_json::Value,
    /// The trace context stored when this job was enqueued. The Rust worker
    /// reads the column directly; yt-dlp-ingest claims over HTTP, so it needs
    /// the value handed to it or its spans start a trace of their own.
    #[serde(skip_serializing_if = "Option::is_none")]
    traceparent: Option<String>,
}

async fn claim_job(
    _auth: InternalAuth,
    State(st): State<AppState>,
    Json(req): Json<ClaimRequest>,
) -> ApiResult<axum::response::Response> {
    use axum::response::IntoResponse;
    if let Some(job) = st
        .queue
        .claim(req.kind, std::time::Duration::from_secs(req.lease_secs))
        .await?
    {
        Ok(Json(ClaimResponse {
            id: job.id,
            traceparent: job.traceparent,
            payload: job.payload.0,
        })
        .into_response())
    } else {
        Ok(StatusCode::NO_CONTENT.into_response())
    }
}
