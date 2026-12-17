//! A Spotify playlist imported track by track (Android milestone M18).
//!
//! Spotify only says which recordings, and in what order. For each track two
//! questions run side by side: which YouTube video is the recording (yt-dlp-ingest
//! hears the candidates against Spotify's preview) and who has it on Soulseek, and
//! in what quality. Each track then gets a suggested source, which the user can
//! change; nothing is downloaded until they confirm a plan.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::types::Json as Jsonb;
use uuid::Uuid;

use bvault_jobs::{
    FoundTrack, Job, JobKind, JobStatus, Named, SearchMode, SoulseekDownloadJob, SoulseekSearchJob,
    SoulseekSearchResult, SpotifyTrack, YoutubeCandidate, YoutubeCheckJob, YoutubeHeard,
    YtDlpIngestJob,
};

use crate::error::{ApiResult, GatewayError};
use crate::routes::{produced_hash, AuthUser, CANCELLED};
use crate::state::AppState;
use crate::youtube::{self, file_when_done_at, SpotifyPlaylist};

/// A Soulseek search older than this is asked again: who is online changes.
const SEARCH_FRESH_HOURS: i64 = 24;
/// The same length as on Spotify, give or take.
const SAME_LENGTH_SECS: f64 = 2.0;
/// Formats without loss; anything else is judged by its bitrate.
const LOSSLESS: [&str; 6] = ["flac", "wav", "aiff", "aif", "alac", "ape"];
/// Soulseek options shown for one track.
const MAX_OPTIONS: usize = 8;

// ---- starting -------------------------------------------------------------------

#[derive(Deserialize)]
pub struct StartImport {
    url: String,
}

#[derive(Serialize)]
pub struct ImportStarted {
    id: Uuid,
}

pub async fn start(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<StartImport>,
) -> ApiResult<Json<ImportStarted>> {
    let spotify_id = playlist_id(&req.url)
        .ok_or_else(|| GatewayError::BadRequest("not a Spotify playlist link".into()))?;
    let playlist: SpotifyPlaylist =
        youtube::ask(&st, &user, "/spotify/playlist", &[("url", req.url)]).await?;

    let (id,): (Uuid,) = sqlx::query_as(
        "insert into spotify_imports (user_id, spotify_id, title) values ($1, $2, $3) returning id",
    )
    .bind(user.id)
    .bind(&spotify_id)
    .bind(&playlist.title)
    .fetch_one(st.meta.pool())
    .await?;

    // Asked before, for this or another playlist: the answers still hold.
    let check_keys: Vec<String> = playlist
        .tracks
        .iter()
        .map(|t| check_key(&user, &t.id))
        .collect();
    let checked = st.queue.latest(JobKind::YoutubeCheck, &check_keys).await?;
    let prompts: Vec<String> = playlist.tracks.iter().map(|t| prompt(&t.track)).collect();
    let search_keys: Vec<String> = prompts.iter().map(|p| search_key(&user, p)).collect();
    let searched = st
        .queue
        .latest(JobKind::SoulseekSearch, &search_keys)
        .await?;
    let fresh = Utc::now() - Duration::hours(SEARCH_FRESH_HOURS);

    for (position, ((track, check_key), (prompt, search_key))) in playlist
        .tracks
        .iter()
        .zip(&check_keys)
        .zip(prompts.iter().zip(&search_keys))
        .enumerate()
    {
        let check_job = match checked.get(check_key) {
            Some(job) if job.status != JobStatus::Dead => job.id,
            _ => {
                let payload = YoutubeCheckJob {
                    user_id: user.id.to_string(),
                    wanted: track.track.clone(),
                };
                st.queue
                    .enqueue(JobKind::YoutubeCheck, check_key, &payload, 1)
                    .await?
            }
        };
        let search_job = if !st.config.soulseek_enabled {
            None
        } else {
            Some(match searched.get(search_key) {
                Some(job) if job.status != JobStatus::Dead && job.created_at > fresh => job.id,
                _ => {
                    let payload = SoulseekSearchJob {
                        user_id: user.id.to_string(),
                        prompt: prompt.clone(),
                        mode: SearchMode::Words,
                    };
                    st.queue
                        .enqueue(JobKind::SoulseekSearch, search_key, &payload, 1)
                        .await?
                }
            })
        };
        sqlx::query(
            "insert into spotify_import_tracks
               (import_id, position, spotify_id, track, check_job, search_job)
             values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(id)
        .bind(position as i32)
        .bind(&track.id)
        .bind(Jsonb(&track.track))
        .bind(check_job)
        .bind(search_job)
        .execute(st.meta.pool())
        .await?;
    }
    Ok(Json(ImportStarted { id }))
}

/// The id in a link to a playlist, in any of the forms the Spotify app shares.
fn playlist_id(url: &str) -> Option<String> {
    ["/playlist/", "spotify:playlist:"]
        .iter()
        .find_map(|marker| {
            let rest = &url[url.find(marker)? + marker.len()..];
            let id: String = rest
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect();
            (id.len() == 22).then_some(id)
        })
}

fn check_key(user: &AuthUser, spotify_id: &str) -> String {
    format!("{}:{spotify_id}", user.id)
}

/// As soulseek::start_search keys it, so that the same words are one search.
fn search_key(user: &AuthUser, prompt: &str) -> String {
    format!("{}:{:?}:{prompt}", user.id, SearchMode::Words)
}

/// What Soulseek is asked for: the first artist and the title without what it adds
/// ("- Remastered", "(feat. …)"), since every word has to be in a file's path.
fn prompt(track: &SpotifyTrack) -> String {
    let title = track
        .title
        .split([' ', '\u{a0}'])
        .collect::<Vec<_>>()
        .join(" ");
    let core = title
        .split(" - ")
        .next()
        .unwrap_or(&title)
        .split(['(', '['])
        .next()
        .unwrap_or(&title)
        .trim();
    match track.artists.first() {
        Some(artist) => format!("{artist} {core}"),
        None => core.to_string(),
    }
}

// ---- listing ----------------------------------------------------------------------

#[derive(Serialize)]
pub struct ImportSummary {
    id: Uuid,
    title: String,
    tracks: i64,
    created_at: DateTime<Utc>,
}

pub async fn list(
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<Vec<ImportSummary>>> {
    let rows: Vec<(Uuid, String, i64, DateTime<Utc>)> = sqlx::query_as(
        "select i.id, i.title, count(t.position), i.created_at
         from spotify_imports i left join spotify_import_tracks t on t.import_id = i.id
         where i.user_id = $1
         group by i.id order by i.created_at desc limit 20",
    )
    .bind(user.id)
    .fetch_all(st.meta.pool())
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|(id, title, tracks, created_at)| ImportSummary {
                id,
                title,
                tracks,
                created_at,
            })
            .collect(),
    ))
}

// ---- what there is to choose from -------------------------------------------------

struct Import {
    title: String,
    playlist_id: Option<Uuid>,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct Row {
    position: i32,
    spotify_id: String,
    track: Jsonb<SpotifyTrack>,
    check_job: Option<i64>,
    search_job: Option<i64>,
    choice: Option<Jsonb<Value>>,
    download_job: Option<i64>,
}

async fn import_of(st: &AppState, user: &AuthUser, id: Uuid) -> ApiResult<(Import, Vec<Row>)> {
    let (title, playlist_id, created_at): (String, Option<Uuid>, DateTime<Utc>) = sqlx::query_as(
        "select title, playlist_id, created_at from spotify_imports where id = $1 and user_id = $2",
    )
    .bind(id)
    .bind(user.id)
    .fetch_optional(st.meta.pool())
    .await?
    .ok_or(GatewayError::NotFound)?;
    let rows = sqlx::query_as::<_, Row>(
        "select position, spotify_id, track, check_job, search_job, choice, download_job
         from spotify_import_tracks where import_id = $1 order by position",
    )
    .bind(id)
    .fetch_all(st.meta.pool())
    .await?;
    Ok((
        Import {
            title,
            playlist_id,
            created_at,
        },
        rows,
    ))
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Youtube,
    Soulseek,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum Lane {
    /// Not answered yet.
    Searching,
    /// YouTube: the recording, heard. Soulseek: lossless or 320, the same length.
    Found,
    /// Soulseek only: there, but worse or of another length.
    Weak,
    NotFound,
    Failed,
    /// Soulseek isn't set up on this server.
    Off,
}

#[derive(Serialize)]
struct YoutubeLane {
    state: Lane,
    video_id: Option<String>,
    codec: Option<String>,
    kbps: Option<u32>,
    /// Of the video found, or else of the closest one heard.
    similarity: Option<f64>,
}

#[derive(Serialize, Clone)]
struct SoulseekOption {
    /// Its id in the search.
    id: u32,
    file_name: String,
    format: String,
    kbps: Option<u32>,
    duration_secs: Option<u32>,
    size_bytes: u64,
    sources: usize,
    available_now: bool,
    same_length: bool,
    lossless: bool,
}

#[derive(Serialize)]
struct SoulseekLane {
    state: Lane,
    option: Option<SoulseekOption>,
}

#[derive(Serialize)]
struct Progress {
    done: usize,
    /// YouTube: heard to be the recording. Soulseek: lossless or 320, the same length.
    good: usize,
    of: usize,
}

#[derive(Serialize)]
struct DownloadState {
    job_id: i64,
    status: JobStatus,
    error: Option<String>,
}

#[derive(Serialize)]
struct TrackView {
    position: i32,
    spotify_id: String,
    title: String,
    artists: Vec<String>,
    duration_ms: u32,
    preview_url: Option<String>,
    /// In the library already, from an earlier download of this Spotify track.
    owned: bool,
    youtube: YoutubeLane,
    soulseek: SoulseekLane,
    suggested: Option<Source>,
    choice: Option<Value>,
    download: Option<DownloadState>,
}

#[derive(Serialize)]
pub struct ImportView {
    id: Uuid,
    title: String,
    playlist_id: Option<Uuid>,
    created_at: DateTime<Utc>,
    youtube: Progress,
    soulseek: Option<Progress>,
    tracks: Vec<TrackView>,
}

pub async fn view(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<ImportView>> {
    let (import, rows) = import_of(&st, &user, id).await?;
    let ids: Vec<i64> = rows
        .iter()
        .flat_map(|r| [r.check_job, r.search_job, r.download_job])
        .flatten()
        .collect();
    let jobs = st.queue.get_many(&ids).await?;
    let job = |id: Option<i64>| id.and_then(|id| jobs.get(&id));
    let owned = owned(&st, &user, &rows).await?;

    let tracks: Vec<TrackView> = rows
        .into_iter()
        .map(|row| {
            let youtube = youtube_lane(job(row.check_job));
            let soulseek = if st.config.soulseek_enabled {
                soulseek_lane(job(row.search_job), &row.track.0)
            } else {
                SoulseekLane {
                    state: Lane::Off,
                    option: None,
                }
            };
            let suggested = suggest(&youtube, &soulseek);
            let track = row.track.0;
            TrackView {
                position: row.position,
                owned: owned.contains(&row.spotify_id),
                spotify_id: row.spotify_id,
                title: track.title,
                artists: track.artists,
                duration_ms: track.duration_ms,
                preview_url: track.preview_url,
                youtube,
                soulseek,
                suggested,
                choice: row.choice.map(|c| c.0),
                download: job(row.download_job).map(|j| DownloadState {
                    job_id: j.id,
                    status: j.status,
                    error: j.last_error.clone(),
                }),
            }
        })
        .collect();

    let finished = |lane: Lane| lane != Lane::Searching;
    let of = tracks.len();
    Ok(Json(ImportView {
        id,
        title: import.title,
        playlist_id: import.playlist_id,
        created_at: import.created_at,
        youtube: Progress {
            done: tracks.iter().filter(|t| finished(t.youtube.state)).count(),
            good: tracks
                .iter()
                .filter(|t| t.youtube.state == Lane::Found)
                .count(),
            of,
        },
        soulseek: st.config.soulseek_enabled.then(|| Progress {
            done: tracks.iter().filter(|t| finished(t.soulseek.state)).count(),
            good: tracks
                .iter()
                .filter(|t| t.soulseek.state == Lane::Found)
                .count(),
            of,
        }),
        tracks,
    }))
}

/// The Spotify tracks of `rows` the user has in the library from an earlier download
/// of them, whether from another import or from a Spotify link downloaded on its own.
async fn owned(st: &AppState, user: &AuthUser, rows: &[Row]) -> ApiResult<HashSet<String>> {
    let ids: Vec<String> = rows.iter().map(|r| r.spotify_id.clone()).collect();
    let mut produced: Vec<(String, String)> = sqlx::query_as(
        "select t.spotify_id, j.result ->> 'hash'
         from spotify_import_tracks t
         join spotify_imports i on i.id = t.import_id
         join jobs j on j.id = t.download_job
         where i.user_id = $1 and t.spotify_id = any($2)
           and j.status = 'succeeded' and j.result ->> 'hash' is not null",
    )
    .bind(user.id)
    .bind(&ids)
    .fetch_all(st.meta.pool())
    .await?;
    let keys: Vec<String> = ids.iter().map(|id| download_key(user, id)).collect();
    for (key, job) in st.queue.latest(JobKind::YtDlpIngest, &keys).await? {
        if let (Some(hash), Some(id)) = (produced_hash(&job), key.rsplit('/').next()) {
            produced.push((id.to_string(), hash.to_string()));
        }
    }
    let hashes: Vec<String> = produced.iter().map(|(_, h)| h.clone()).collect();
    let kept: HashSet<String> = st
        .meta
        .tracks_by_hash(user.id, &hashes)
        .await?
        .into_iter()
        .map(|t| t.hash)
        .collect();
    Ok(produced
        .into_iter()
        .filter(|(_, hash)| kept.contains(hash))
        .map(|(id, _)| id)
        .collect())
}

fn youtube_lane(job: Option<&Job>) -> YoutubeLane {
    let mut lane = YoutubeLane {
        state: Lane::Searching,
        video_id: None,
        codec: None,
        kbps: None,
        similarity: None,
    };
    let Some(job) = job else { return lane };
    match job.status {
        JobStatus::Succeeded => {
            let heard = heard(job);
            match heard
                .found
                .as_ref()
                .and_then(|id| heard.heard.iter().find(|c| &c.id == id))
            {
                Some(video) => {
                    lane.state = Lane::Found;
                    lane.video_id = Some(video.id.clone());
                    lane.codec = video.codec.clone();
                    lane.kbps = video.kbps;
                    lane.similarity = video.similarity;
                }
                None => {
                    lane.state = Lane::NotFound;
                    lane.similarity = heard
                        .heard
                        .iter()
                        .filter_map(|c| c.similarity)
                        .fold(None, |best, s| Some(best.map_or(s, |b: f64| b.max(s))));
                }
            }
        }
        JobStatus::Dead => lane.state = Lane::Failed,
        _ => {}
    }
    lane
}

fn heard(job: &Job) -> YoutubeHeard {
    job.result
        .as_ref()
        .and_then(|r| serde_json::from_value(r.0.clone()).ok())
        .unwrap_or_default()
}

fn soulseek_lane(job: Option<&Job>, wanted: &SpotifyTrack) -> SoulseekLane {
    let state = match job.map(|j| j.status) {
        Some(JobStatus::Succeeded) => None,
        Some(JobStatus::Dead) => Some(Lane::Failed),
        _ => Some(Lane::Searching),
    };
    if let Some(state) = state {
        return SoulseekLane {
            state,
            option: None,
        };
    }
    let option = job.and_then(|j| soulseek_options(j, wanted).into_iter().next());
    let state = match &option {
        None => Lane::NotFound,
        Some(o) if o.same_length && (o.lossless || o.kbps.is_some_and(|k| k >= 320)) => Lane::Found,
        Some(_) => Lane::Weak,
    };
    SoulseekLane { state, option }
}

fn found(job: &Job) -> SoulseekSearchResult {
    job.result
        .as_ref()
        .and_then(|r| serde_json::from_value(r.0.clone()).ok())
        .unwrap_or_default()
}

/// What a search found that is this track, best first: the same length, then the
/// best sound, then the most people sharing it. A file counts if its path has at
/// least half the words of the title.
fn soulseek_options(job: &Job, wanted: &SpotifyTrack) -> Vec<SoulseekOption> {
    let title = words(&prompt(&SpotifyTrack {
        artists: vec![],
        ..wanted.clone()
    }));
    let secs = f64::from(wanted.duration_ms) / 1000.0;
    let mut options: Vec<SoulseekOption> = found(job)
        .tracks
        .into_iter()
        .filter_map(|track| {
            let best = track.files.first()?;
            let path = words(&best.path);
            let shared = title.iter().filter(|w| path.contains(*w)).count();
            if shared * 2 < title.len().max(1) {
                return None;
            }
            let lossless = LOSSLESS.contains(&best.format.as_str());
            let same_length = best
                .duration_secs
                .is_some_and(|d| (f64::from(d) - secs).abs() <= SAME_LENGTH_SECS);
            Some(SoulseekOption {
                id: track.id,
                file_name: best
                    .path
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or_default()
                    .to_string(),
                format: best.format.clone(),
                kbps: best.kbps,
                duration_secs: best.duration_secs,
                size_bytes: best.size,
                sources: track.files.len(),
                available_now: track.files.iter().any(|f| f.free_slot),
                same_length,
                lossless,
            })
        })
        .collect();
    let quality = |o: &SoulseekOption| {
        if o.lossless {
            10_000
        } else {
            o.kbps.unwrap_or(0)
        }
    };
    options.sort_by(|a, b| {
        (b.same_length, quality(b), b.sources).cmp(&(a.same_length, quality(a), a.sources))
    });
    options.truncate(MAX_OPTIONS);
    options
}

fn words(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !["feat", "ft", "the", "a", "y", "de", "la", "el"].contains(w))
        .map(|w| fold_accents(w))
        .collect()
}

fn fold_accents(word: &str) -> String {
    word.chars()
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            other => other,
        })
        .collect()
}

/// Soulseek when it has the recording in full quality, else YouTube when it heard
/// it; otherwise it is the user's to decide.
fn suggest(youtube: &YoutubeLane, soulseek: &SoulseekLane) -> Option<Source> {
    if soulseek.state == Lane::Found {
        Some(Source::Soulseek)
    } else if youtube.state == Lane::Found {
        Some(Source::Youtube)
    } else {
        None
    }
}

// ---- one track's options ------------------------------------------------------------

#[derive(Serialize)]
pub struct TrackOptions {
    youtube: Vec<YoutubeCandidate>,
    soulseek: Vec<SoulseekOption>,
}

pub async fn options(
    user: AuthUser,
    State(st): State<AppState>,
    Path((id, position)): Path<(Uuid, i32)>,
) -> ApiResult<Json<TrackOptions>> {
    let (_, rows) = import_of(&st, &user, id).await?;
    let row = rows
        .into_iter()
        .find(|r| r.position == position)
        .ok_or(GatewayError::NotFound)?;
    let jobs = st
        .queue
        .get_many(
            &[row.check_job, row.search_job]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>(),
        )
        .await?;
    let youtube = row
        .check_job
        .and_then(|id| jobs.get(&id))
        .filter(|j| j.status == JobStatus::Succeeded)
        .map(|j| heard(j).heard)
        .unwrap_or_default();
    let soulseek = row
        .search_job
        .and_then(|id| jobs.get(&id))
        .filter(|j| j.status == JobStatus::Succeeded)
        .map(|j| soulseek_options(j, &row.track.0))
        .unwrap_or_default();
    Ok(Json(TrackOptions { youtube, soulseek }))
}

// ---- the plan ---------------------------------------------------------------------

#[derive(Deserialize)]
pub struct Plan {
    /// For the playlist the tracks go to the first time; the import's title if absent.
    playlist_name: Option<String>,
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
enum Choice {
    Youtube { position: i32, video_id: String },
    Soulseek { position: i32, option: u32 },
}

#[derive(Serialize)]
pub struct PlanAccepted {
    queued: usize,
    /// Already in the library, and now in the playlist.
    filed: usize,
    playlist_id: Uuid,
}

pub async fn plan(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
    Json(plan): Json<Plan>,
) -> ApiResult<Json<PlanAccepted>> {
    let (import, rows) = import_of(&st, &user, id).await?;
    let rows: HashMap<i32, Row> = rows.into_iter().map(|r| (r.position, r)).collect();
    let jobs = st
        .queue
        .get_many(
            &rows
                .values()
                .flat_map(|r| [r.check_job, r.search_job])
                .flatten()
                .collect::<Vec<_>>(),
        )
        .await?;

    // All of it is checked before anything is asked for.
    let mut asked = Vec::new();
    for choice in &plan.choices {
        let position = match choice {
            Choice::Youtube { position, .. } | Choice::Soulseek { position, .. } => *position,
        };
        let row = rows
            .get(&position)
            .ok_or_else(|| bad("no track at that position"))?;
        let job = |id: Option<i64>| {
            id.and_then(|id| jobs.get(&id))
                .filter(|j| j.status == JobStatus::Succeeded)
        };
        match choice {
            Choice::Youtube { video_id, .. } => {
                let heard = job(row.check_job).map(heard).unwrap_or_default();
                if !heard.heard.iter().any(|c| &c.id == video_id) {
                    return Err(bad("that video was not one of the candidates"));
                }
                asked.push((row, Asked::Youtube(video_id.clone())));
            }
            Choice::Soulseek { option, .. } => {
                let search = job(row.search_job).ok_or_else(|| bad("no Soulseek search"))?;
                let track = found(search)
                    .tracks
                    .into_iter()
                    .find(|t| t.id == *option)
                    .ok_or_else(|| bad("that option is not in the search"))?;
                asked.push((row, Asked::Soulseek(search.id, Box::new(track))));
            }
        }
    }

    let playlist_id = match import.playlist_id {
        Some(playlist) => playlist,
        None => {
            let name = plan
                .playlist_name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(&import.title);
            let playlist = st.meta.create_playlist(user.id, name, None, &[]).await?;
            sqlx::query("update spotify_imports set playlist_id = $1 where id = $2")
                .bind(playlist)
                .bind(id)
                .execute(st.meta.pool())
                .await?;
            playlist
        }
    };
    // Each track's place in the playlist is Spotify's, whenever it is confirmed.
    let place = |position: i32| import.created_at + Duration::milliseconds(i64::from(position));

    let mut queued = 0;
    for (row, asked) in asked {
        let track = &row.track.0;
        // Chosen again, as when one waiting for a Soulseek user is to come from YouTube.
        if let Some(earlier) = row.download_job {
            if st
                .queue
                .get(earlier)
                .await?
                .is_some_and(|j| j.status == JobStatus::Pending)
            {
                st.queue.mark_dead(earlier, CANCELLED).await?;
            }
        }
        let job_id = match asked {
            Asked::Youtube(video_id) => {
                let payload = YtDlpIngestJob {
                    url: track_url(&row.spotify_id),
                    user_id: user.id.to_string(),
                    title: Some(display(track)),
                    wanted: Some(SpotifyTrack {
                        video_id: Some(video_id),
                        ..track.clone()
                    }),
                };
                st.queue
                    .enqueue(
                        JobKind::YtDlpIngest,
                        &download_key(&user, &row.spotify_id),
                        &payload,
                        1,
                    )
                    .await?
            }
            Asked::Soulseek(search_id, found) => {
                let key = format!("{}:{search_id}:{}", user.id, found.id);
                let payload = SoulseekDownloadJob {
                    user_id: user.id.to_string(),
                    search_id,
                    track: *found,
                    named: Some(Named {
                        title: track.title.clone(),
                        artist: (!track.artists.is_empty()).then(|| track.artists.join(", ")),
                    }),
                };
                st.queue
                    .enqueue(JobKind::SoulseekDownload, &key, &payload, 1)
                    .await?
            }
        };
        file_when_done_at(
            &st,
            user.id,
            job_id,
            &[playlist_id],
            Some(place(row.position)),
        )
        .await?;
        let choice = match plan.choices.iter().find(|c| match c {
            Choice::Youtube { position, .. } | Choice::Soulseek { position, .. } => {
                *position == row.position
            }
        }) {
            Some(Choice::Youtube { video_id, .. }) => {
                json!({"source": "youtube", "video_id": video_id})
            }
            Some(Choice::Soulseek { option, .. }) => {
                json!({"source": "soulseek", "option": option})
            }
            None => Value::Null,
        };
        sqlx::query(
            "update spotify_import_tracks set choice = $1, download_job = $2
             where import_id = $3 and position = $4",
        )
        .bind(Jsonb(choice))
        .bind(job_id)
        .bind(id)
        .bind(row.position)
        .execute(st.meta.pool())
        .await?;
        queued += 1;
    }

    let filed = file_owned(&st, &user, &rows, playlist_id, place).await?;
    Ok(Json(PlanAccepted {
        queued,
        filed,
        playlist_id,
    }))
}

enum Asked {
    Youtube(String),
    Soulseek(i64, Box<FoundTrack>),
}

/// Put the tracks already in the library, and not downloaded by this import, in
/// the playlist at their place. Returns how many joined it.
async fn file_owned(
    st: &AppState,
    user: &AuthUser,
    rows: &HashMap<i32, Row>,
    playlist: Uuid,
    place: impl Fn(i32) -> DateTime<Utc>,
) -> ApiResult<usize> {
    let pending: Vec<&Row> = rows.values().filter(|r| r.download_job.is_none()).collect();
    if pending.is_empty() {
        return Ok(0);
    }
    let ids: Vec<String> = pending.iter().map(|r| r.spotify_id.clone()).collect();
    let produced: Vec<(String, String)> = sqlx::query_as(
        "select distinct on (t.spotify_id) t.spotify_id, j.result ->> 'hash'
         from spotify_import_tracks t
         join spotify_imports i on i.id = t.import_id
         join jobs j on j.id = t.download_job
         where i.user_id = $1 and t.spotify_id = any($2)
           and j.status = 'succeeded' and j.result ->> 'hash' is not null
         order by t.spotify_id, j.id desc",
    )
    .bind(user.id)
    .bind(&ids)
    .fetch_all(st.meta.pool())
    .await?;
    let mut hashes: HashMap<String, String> = produced.into_iter().collect();
    let keys: Vec<String> = ids.iter().map(|id| download_key(user, id)).collect();
    for (key, job) in st.queue.latest(JobKind::YtDlpIngest, &keys).await? {
        if let (Some(hash), Some(id)) = (produced_hash(&job), key.rsplit('/').next()) {
            hashes
                .entry(id.to_string())
                .or_insert_with(|| hash.to_string());
        }
    }
    let mut filed = 0;
    for row in pending {
        let Some(hash) = hashes.get(&row.spotify_id) else {
            continue;
        };
        let done = sqlx::query(
            "insert into playlist_tracks (playlist_id, hash, added_at)
             select p.id, ut.hash, $4
             from playlists p join user_tracks ut on ut.user_id = $1 and ut.hash = $3
             where p.id = $2 and p.user_id = $1
             on conflict do nothing",
        )
        .bind(user.id)
        .bind(playlist)
        .bind(hash)
        .bind(place(row.position))
        .execute(st.meta.pool())
        .await?;
        filed += done.rows_affected() as usize;
    }
    Ok(filed)
}

/// Where a download was chosen.
#[derive(Serialize)]
pub struct ImportRef {
    id: Uuid,
    position: i32,
}

/// The import and track each of these downloads was chosen for, by job id.
pub async fn of_downloads(
    st: &AppState,
    user: &AuthUser,
    job_ids: &[i64],
) -> ApiResult<HashMap<i64, ImportRef>> {
    let rows: Vec<(i64, Uuid, i32)> = sqlx::query_as(
        "select t.download_job, t.import_id, t.position
         from spotify_import_tracks t join spotify_imports i on i.id = t.import_id
         where i.user_id = $1 and t.download_job = any($2)",
    )
    .bind(user.id)
    .bind(job_ids)
    .fetch_all(st.meta.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|(job, id, position)| (job, ImportRef { id, position }))
        .collect())
}

fn bad(why: &str) -> GatewayError {
    GatewayError::BadRequest(why.into())
}

fn track_url(spotify_id: &str) -> String {
    format!("https://open.spotify.com/track/{spotify_id}")
}

/// The key a download of this Spotify track has, from an import or a batch.
fn download_key(user: &AuthUser, spotify_id: &str) -> String {
    format!("{}:{}", user.id, track_url(spotify_id))
}

fn display(track: &SpotifyTrack) -> String {
    if track.artists.is_empty() {
        track.title.clone()
    } else {
        format!("{} - {}", track.artists.join(", "), track.title)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_playlist_is_known_by_its_id_in_every_link() {
        let id = "37i9dQZF1DX6J5NfMJS675";
        for url in [
            format!("https://open.spotify.com/playlist/{id}?si=x"),
            format!("https://open.spotify.com/intl-es/playlist/{id}"),
            format!("spotify:playlist:{id}"),
        ] {
            assert_eq!(playlist_id(&url).as_deref(), Some(id), "{url}");
        }
        assert_eq!(
            playlist_id("https://open.spotify.com/album/37i9dQZF1DX6J5NfMJS675"),
            None
        );
    }

    #[test]
    fn soulseek_is_asked_for_the_artist_and_the_bare_title() {
        let track = |title: &str| SpotifyTrack {
            title: title.into(),
            artists: vec!["Dúo".into(), "Otro".into()],
            duration_ms: 1,
            preview_url: None,
            video_id: None,
        };
        assert_eq!(prompt(&track("Besos - Remastered 2005")), "Dúo Besos");
        assert_eq!(prompt(&track("Besos (feat. Otro)")), "Dúo Besos");
        assert_eq!(prompt(&track("Besos")), "Dúo Besos");
    }
}
