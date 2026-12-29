//! What clients ask about YouTube: searching, reading playlists and the cookies
//! that let the server do it as the user. Downloading itself is a queued job, which
//! yt-dlp-ingest claims on its own.

use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::Instrument;
use uuid::Uuid;

use bvault_jobs::{JobKind, JobStatus, SpotifyTrack, YtDlpIngestJob};
use bvault_meta::SearchResult;

use crate::error::{ApiResult, GatewayError};
use crate::routes::{produced_hash, request_analysis, AuthUser, InternalAuth};
use crate::state::AppState;

// ---- questions for yt-dlp-ingest -------------------------------------------

#[derive(Deserialize)]
pub struct SearchQuery {
    q: String,
    #[serde(default = "default_search_limit")]
    limit: i64,
}
fn default_search_limit() -> i64 {
    10
}

pub async fn search(
    user: AuthUser,
    State(st): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Vec<SearchResult>>> {
    let params = [("q", query.q), ("limit", query.limit.to_string())];
    ask(&st, &user, "/search", &params).await.map(Json)
}

#[derive(Deserialize)]
pub struct PlaylistQuery {
    url: String,
}

#[derive(Serialize, Deserialize)]
pub struct YoutubePlaylist {
    title: String,
    url: String,
    entries: Vec<SearchResult>,
}

pub async fn playlist(
    user: AuthUser,
    State(st): State<AppState>,
    Query(query): Query<PlaylistQuery>,
) -> ApiResult<Json<YoutubePlaylist>> {
    ask(&st, &user, "/playlist", &[("url", query.url)])
        .await
        .map(Json)
}

/// A public Spotify playlist: which recordings, in which order. The audio comes
/// from YouTube, a track at a time, as `ingest_batch` downloads.
#[derive(Serialize, Deserialize)]
pub struct SpotifyPlaylist {
    pub(crate) title: String,
    pub(crate) tracks: Vec<SpotifyPlaylistTrack>,
}

#[derive(Serialize, Deserialize)]
pub struct SpotifyPlaylistTrack {
    /// Spotify's id of the track.
    pub(crate) id: String,
    #[serde(flatten)]
    pub(crate) track: SpotifyTrack,
}

pub async fn spotify_playlist(
    user: AuthUser,
    State(st): State<AppState>,
    Query(query): Query<PlaylistQuery>,
) -> ApiResult<Json<SpotifyPlaylist>> {
    ask(&st, &user, "/spotify/playlist", &[("url", query.url)])
        .await
        .map(Json)
}

#[derive(Serialize, Deserialize)]
pub struct YoutubePlaylistSummary {
    title: String,
    url: String,
    entry_count: Option<u32>,
}

/// Only YouTube can say whether the cookies still work, and this is the question
/// it answers with certainty, so the answer is remembered.
pub async fn my_playlists(
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<Vec<YoutubePlaylistSummary>>> {
    if !stored_cookies(&st, user.id)
        .await?
        .is_some_and(|c| signed_in(&c))
    {
        return Err(GatewayError::YoutubeSignIn);
    }
    let answer = ask(&st, &user, "/my-playlists", &[]).await;
    match &answer {
        Ok(_) => st.meta.mark_youtube_cookies(user.id, false).await?,
        Err(GatewayError::YoutubeSignIn) => st.meta.mark_youtube_cookies(user.id, true).await?,
        Err(_) => {}
    }
    answer.map(Json)
}

/// GET `route` from yt-dlp-ingest on behalf of `user`.
pub(crate) async fn ask<T: DeserializeOwned>(
    st: &AppState,
    user: &AuthUser,
    route: &'static str,
    params: &[(&str, String)],
) -> ApiResult<T> {
    let service_url = st
        .config
        .yt_dlp_service_url
        .as_deref()
        .ok_or_else(|| GatewayError::BadRequest("yt-dlp service not configured".into()))?;

    // A `client` span, which is the outgoing half of this dependency's
    // service-graph edge and what gives Tempo a per-dependency error rate and
    // latency for "is yt-dlp-ingest healthy?". The route is the template, not
    // the query — that is user text and would be unbounded cardinality.
    let span = bvault_telemetry::client_span("GET", "yt-dlp-ingest", route);

    let sent = async {
        let mut req = st
            .http
            .get(format!("{}{route}", service_url.trim_end_matches('/')))
            .query(params)
            // Reading a long playlist takes a page request per hundred videos.
            .timeout(Duration::from_secs(55))
            .header("X-User-Id", user.id.to_string());

        if let Some(key) = &st.config.internal_api_key {
            req = req.header("X-Internal-Key", key); // symmetric internal auth
        }
        // Injected from inside the client span so the callee's server span
        // becomes its child — that parent-child link is what Tempo pairs on.
        // Internal hops only; third-party calls (Drive, YouTube) get no trace
        // headers.
        if let Some(traceparent) = bvault_telemetry::current_traceparent() {
            req = req.header(bvault_telemetry::TRACEPARENT, traceparent);
        }
        req.send().await
    }
    .instrument(span.clone())
    .await;

    let resp = match sent {
        Ok(resp) => {
            bvault_telemetry::record_client_outcome(&span, Some(resp.status().as_u16()));
            resp
        }
        Err(e) => {
            // Never reached the service at all — no status to record.
            bvault_telemetry::record_client_outcome(&span, None);
            return Err(GatewayError::Internal(format!("yt-dlp {route}: {e}")));
        }
    };
    match resp.status() {
        StatusCode::OK => resp
            .json()
            .await
            .map_err(|e| GatewayError::Internal(format!("yt-dlp {route}: {e}"))),
        StatusCode::BAD_REQUEST => Err(GatewayError::BadRequest("not a playlist link".into())),
        StatusCode::NOT_FOUND => Err(GatewayError::NotFound),
        StatusCode::PRECONDITION_FAILED => Err(GatewayError::YoutubeSignIn),
        status => Err(GatewayError::Internal(format!("yt-dlp {route}: {status}"))),
    }
}

// ---- many downloads at once -------------------------------------------------

/// Far above any real playlist, and still a bounded amount of work per request.
const MAX_BATCH: usize = 1000;

#[derive(Deserialize)]
pub struct BatchRequest {
    videos: Vec<BatchVideo>,
    /// The user's playlists every one of the tracks joins.
    #[serde(default)]
    playlist_ids: Vec<Uuid>,
}

#[derive(Deserialize)]
struct BatchVideo {
    /// A YouTube video, or the page of a Spotify track if `wanted` is there.
    url: String,
    title: Option<String>,
    /// The Spotify track to find on YouTube.
    #[serde(rename = "match", default)]
    wanted: Option<SpotifyTrack>,
}

/// May yt-dlp be pointed at `url`? Only at YouTube and at a single SoundCloud
/// track: it runs inside the cluster, and would fetch any address it is given.
pub fn downloadable(url: &str) -> bool {
    const YOUTUBE: [&str; 5] = [
        "https://www.youtube.com/",
        "https://youtube.com/",
        "https://m.youtube.com/",
        "https://music.youtube.com/",
        "https://youtu.be/",
    ];
    YOUTUBE.iter().any(|start| url.starts_with(start)) || crate::soundcloud::is_track(url)
}

/// Is `video` a Spotify track to look for, and one described within reason?
fn valid_spotify(video: &BatchVideo) -> bool {
    let Some(wanted) = &video.wanted else {
        return true;
    };
    let id = video.url.strip_prefix("https://open.spotify.com/track/");
    id.is_some_and(|id| id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        && !wanted.title.trim().is_empty()
        && wanted.title.len() <= 300
        && wanted.artists.len() <= 30
        && wanted.artists.iter().all(|a| a.len() <= 200)
        && wanted.preview_url.as_ref().is_none_or(|u| u.len() <= 500)
}

#[derive(Serialize, Default)]
pub struct BatchResponse {
    /// To be downloaded, or being downloaded already.
    queued: usize,
    /// Downloaded in the past: added to the playlists without downloading again.
    reused: usize,
    /// Downloaded before the server recorded which track came out of it, so they
    /// are in the library but could not be added to the playlists.
    unknown: usize,
}

/// A whole YouTube playlist in one request, so that closing the app half way
/// can't leave it half asked for.
pub async fn ingest_batch(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<BatchRequest>,
) -> ApiResult<Json<BatchResponse>> {
    if req.videos.len() > MAX_BATCH {
        return Err(GatewayError::BadRequest(format!(
            "at most {MAX_BATCH} videos at once"
        )));
    }
    if !req.videos.iter().all(valid_spotify) {
        return Err(GatewayError::BadRequest(
            "a Spotify track is named by its page".into(),
        ));
    }
    if !req
        .videos
        .iter()
        .all(|v| v.wanted.is_some() || downloadable(&v.url))
    {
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

    let key = |url: &str| format!("{}:{url}", user.id);
    let keys: Vec<String> = req.videos.iter().map(|v| key(&v.url)).collect();
    let earlier = st.queue.latest(JobKind::YtDlpIngest, &keys).await?;
    let hashes: Vec<String> = earlier
        .values()
        .filter_map(|job| produced_hash(job).map(str::to_string))
        .collect();
    // Downloaded, but deleted from the library since: worth downloading again.
    let owned = st.meta.tracks_by_hash(user.id, &hashes).await?;
    let owned = |hash: &str| owned.iter().find(|track| track.hash == hash);

    let mut response = BatchResponse::default();
    for video in req.videos {
        let dedup_key = key(&video.url);
        let done = earlier
            .get(&dedup_key)
            .filter(|job| job.status == JobStatus::Succeeded);
        let job_id = match done.map(|job| (job.id, produced_hash(job))) {
            Some((_, None)) => {
                response.unknown += 1;
                continue;
            }
            Some((id, Some(hash))) if owned(hash).is_some() => {
                response.reused += 1;
                if let Some(track) = owned(hash) {
                    // It may have been analyzed when the analyzer was worse.
                    request_analysis(&st, hash, &track.raw_location, track.title.clone()).await?;
                }
                id
            }
            _ => {
                response.queued += 1;
                let payload = YtDlpIngestJob {
                    url: video.url,
                    user_id: user.id.to_string(),
                    title: video.title,
                    wanted: video.wanted,
                };
                st.queue
                    .enqueue(JobKind::YtDlpIngest, &dedup_key, &payload, 1)
                    .await?
            }
        };
        if !req.playlist_ids.is_empty() {
            file_when_done(&st, user.id, job_id, &req.playlist_ids).await?;
        }
    }
    Ok(Json(response))
}

/// Make the track a job produces join `playlists`, now or when it finishes.
pub async fn file_when_done(
    st: &AppState,
    user_id: Uuid,
    job_id: i64,
    playlists: &[Uuid],
) -> ApiResult<()> {
    file_when_done_at(st, user_id, job_id, playlists, None).await
}

/// As [`file_when_done`], taking its place in the playlists at `at`, not now.
pub async fn file_when_done_at(
    st: &AppState,
    user_id: Uuid,
    job_id: i64,
    playlists: &[Uuid],
    at: Option<DateTime<Utc>>,
) -> ApiResult<()> {
    st.meta
        .add_job_playlists(user_id, job_id, playlists, at)
        .await?;
    // The job may be an earlier request's, finished just before the line above:
    // report_job then found no playlists, so it falls to us.
    if let Some(hash) = st.queue.get(job_id).await?.as_ref().and_then(produced_hash) {
        st.meta.file_job_track(user_id, job_id, hash).await?;
    }
    Ok(())
}

// ---- cookies ------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
pub struct Cookies {
    cookies_txt: String,
}

/// For yt-dlp-ingest only: a client has no use for them, and a stolen session
/// must not become a stolen Google account.
pub async fn get_cookies(
    _internal: InternalAuth,
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<Cookies>> {
    let cookies_txt = stored_cookies(&st, user.id)
        .await?
        .ok_or(GatewayError::NotFound)?;
    Ok(Json(Cookies { cookies_txt }))
}

async fn stored_cookies(st: &AppState, user_id: Uuid) -> ApiResult<Option<String>> {
    let Some(ciphertext) = st.meta.youtube_cookies(user_id).await? else {
        return Ok(None);
    };
    bvault_auth::decrypt_cookie(&ciphertext, &st.config.cookie_encryption_key)
        .map(Some)
        .map_err(|e| GatewayError::Internal(format!("Failed to decrypt cookies: {e}")))
}

/// Do these cookies.txt lines identify a Google account? YouTube hands cookies to
/// anonymous visitors too, and downloads used to store those.
fn signed_in(cookies_txt: &str) -> bool {
    const PROOF: [&str; 3] = ["SAPISID", "__Secure-1PAPISID", "__Secure-3PAPISID"];
    cookies_txt.lines().any(|line| {
        // domain, subdomains, path, secure, expiry, name, value
        let mut fields = line.split('\t').skip(5);
        fields.next().is_some_and(|name| PROOF.contains(&name))
            && fields.next().is_some_and(|value| !value.trim().is_empty())
    })
}

/// From the user, new cookies; from yt-dlp-ingest, the same ones as YouTube
/// rotated them.
pub async fn set_cookies(
    user: AuthUser,
    State(st): State<AppState>,
    Json(cookies): Json<Cookies>,
) -> ApiResult<StatusCode> {
    let ciphertext =
        bvault_auth::encrypt_cookie(&cookies.cookies_txt, &st.config.cookie_encryption_key)
            .map_err(|e| GatewayError::Internal(format!("Failed to encrypt cookies: {e}")))?;
    if user.session.is_some() {
        st.meta
            .set_youtube_cookies(user.id, Some(&ciphertext))
            .await?;
    } else {
        st.meta
            .refresh_youtube_cookies(user.id, &ciphertext)
            .await?;
    }
    Ok(StatusCode::OK)
}

pub async fn delete_cookies(user: AuthUser, State(st): State<AppState>) -> ApiResult<StatusCode> {
    st.meta.set_youtube_cookies(user.id, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub struct CookieStatus {
    status: &'static str,
    checked_at: Option<DateTime<Utc>>,
}

pub async fn cookie_status(
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<CookieStatus>> {
    let connected = stored_cookies(&st, user.id)
        .await?
        .is_some_and(|cookies| signed_in(&cookies));
    let (expired, checked_at) = st.meta.youtube_cookie_state(user.id).await?;
    let status = match (connected, expired) {
        (false, _) => "missing",
        (true, true) => "expired",
        (true, false) => "ok",
    };
    Ok(Json(CookieStatus { status, checked_at }))
}

/// Does a failed download mean YouTube no longer recognises the user? Cut before
/// "you're", which yt-dlp spells with either apostrophe.
pub fn rejects_cookies(error: &str) -> bool {
    error.contains("Sign in to confirm you") && error.contains("not a bot")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_an_account_from_an_anonymous_visit() {
        let visit = "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tYSC\tabc\n";
        assert!(!signed_in(visit));
        assert!(!signed_in(""));
        let account = format!("{visit}.youtube.com\tTRUE\t/\tTRUE\t0\t__Secure-3PAPISID\tabc\r\n");
        assert!(signed_in(&account));
        let signed_out = format!("{visit}.youtube.com\tTRUE\t/\tTRUE\t0\tSAPISID\t\n");
        assert!(!signed_in(&signed_out));
    }

    #[test]
    fn only_youtube_and_soundcloud_tracks_are_downloaded() {
        assert!(downloadable("https://www.youtube.com/watch?v=abc"));
        assert!(downloadable("https://youtu.be/abc"));
        assert!(downloadable("https://music.youtube.com/watch?v=abc"));
        assert!(downloadable("https://soundcloud.com/artist/track"));
        assert!(!downloadable("https://soundcloud.com/artist/sets/set"));
        assert!(!downloadable("http://www.youtube.com/watch?v=abc"));
        assert!(!downloadable("https://www.youtube.com.evil.example/x"));
        assert!(!downloadable("http://169.254.169.254/latest/meta-data"));
        assert!(!downloadable("file:///etc/passwd"));
    }

    #[test]
    fn only_a_bot_check_rejects_the_cookies() {
        assert!(rejects_cookies("Sign in to confirm you're not a bot"));
        assert!(rejects_cookies(
            "Sign in to confirm you\u{2019}re not a bot"
        ));
        assert!(!rejects_cookies("Sign in to confirm your age"));
        assert!(!rejects_cookies("This video is unavailable"));
    }
}
