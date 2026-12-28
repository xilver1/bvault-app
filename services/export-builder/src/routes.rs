//! HTTP surface for the stateless reconcile transfer.
//!
//! - `POST /exports` builds the export into staging and returns `{export_id,
//!   manifest}`, or only the id if asked to do it in the background.
//! - `GET /exports/{id}` says how that is going and, once ready, returns the same.
//! - `POST /exports/inspect` reads the database of a USB nobody has a record of.
//! - `GET /exports/{id}/manifest` re-serves the manifest (the plan) — the client
//!   fetches it on resume to re-diff against the USB.
//! - `GET /exports/{id}/files/{*path}` streams one file: a rendered file from
//!   staging, or raw audio from the music store, resolved by the server so the
//!   client never sees internal locations.
//! - `DELETE /exports/{id}` drops the staging after a completed transfer.
//!
//! No transfer/session state lives here: the client enumerates the USB, diffs
//! against the manifest, and pulls what's missing. Two small on-disk files per
//! export make the server restart-tolerant: `manifest.json` (client-facing) and
//! `sources.json` (server-internal `usb_path -> raw_location` for audio).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use axum::body::{Body, Bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio_util::io::ReaderStream;
use tower_http::trace::TraceLayer;
use uuid::Uuid;

use base64::prelude::{Engine, BASE64_STANDARD};
use bvault_export::{
    assign_ids, build_export, kept_id, read_kept, read_pdb, CuePoint, ExportInput, ExportTrack,
    HotCueColor, KeptTrack, Manifest, Marks, PlaylistInput, Source,
};

use crate::builds::Progress;
use crate::error::{ApiResult, ExportError};
use crate::staging::{self, OWNER};
use crate::state::AppState;

/// Largest request body: the `export.pdb` of a stick, or the content of a new
/// export. A database of 10,000 tracks takes about 5 MB; inside an export that
/// keeps another program's tracks it travels in base64, a third more.
const MAX_BODY: usize = 32 * 1024 * 1024;

/// Authenticated user, resolved from the `Authorization: Bearer <token>`
/// session token. Every export route is scoped to this id — the service is
/// reachable directly through the ingress, so it authenticates itself rather
/// than trusting an upstream. Mirrors the gateway's check: hash the token, look
/// up the (unexpired) session.
pub struct AuthUser {
    pub id: Uuid,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = ExportError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .ok_or(ExportError::Unauthorized)?;

        let session = state
            .meta
            .lookup_session(&bvault_auth::hash_token(token), state.config.session_ttl)
            .await?
            .ok_or(ExportError::Unauthorized)?;

        Ok(AuthUser {
            id: session.user_id,
        })
    }
}

/// Guard an export-id-scoped route: the on-disk `owner` marker written at build
/// time must match the caller. Returns `NotFound` rather than `Forbidden` so a
/// probe can't tell "someone else's export" apart from "no such export".
async fn assert_owner(dir: &std::path::Path, user: &AuthUser) -> ApiResult<()> {
    let owner = tokio::fs::read_to_string(dir.join(OWNER))
        .await
        .map_err(|_| ExportError::NotFound)?;
    if owner.trim() != user.id.to_string() {
        return Err(ExportError::NotFound);
    }
    Ok(())
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/exports", post(create_export))
        .route("/exports/inspect", post(inspect))
        .route("/exports/{id}/manifest", get(get_manifest))
        .route("/exports/{id}/files/{*path}", get(serve_file))
        .route("/exports/{id}", get(export_status).delete(delete_export))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        // Same server-span middleware as the gateway, so both services' traces
        // share one shape in Tempo. Outside the router, for matched-route names.
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(bvault_telemetry::http::OtelMakeSpan)
                .on_response(bvault_telemetry::http::OtelOnResponse),
        )
        .with_state(state)
}

/// What the USB should hold once the transfer ends: the whole of it, since the
/// database is always rendered complete. Either the server's playlists as they
/// are now, or explicit content merged by a client that knows what's on the USB.
#[derive(Deserialize)]
struct CreateExport {
    #[serde(default)]
    playlist_ids: Option<Vec<Uuid>>,
    #[serde(default)]
    playlists: Option<Vec<ExplicitPlaylist>>,
    /// Ids the tracks already have on the USB.
    #[serde(default)]
    track_ids: HashMap<String, u32>,
    #[serde(default)]
    profile_name: Option<String>,
    /// Ids, on the stick, of tracks another program put there, to keep as they
    /// are. Playlists name them as `kept:<id>`.
    #[serde(default)]
    keep: Vec<u32>,
    /// The stick's `export.pdb`, base64, when [`Self::keep`] names tracks: their
    /// rows are taken from it.
    #[serde(default)]
    stick_pdb: Option<String>,
    /// Answer right away and prepare it meanwhile, see [`export_status`].
    #[serde(default)]
    background: bool,
}

#[derive(Deserialize)]
struct ExplicitPlaylist {
    name: String,
    hashes: Vec<String>,
}

#[derive(Serialize)]
struct CreateExportResponse {
    export_id: Uuid,
    manifest: Manifest,
    /// Final id of every exported track; the client keeps them for next time.
    track_ids: BTreeMap<String, u32>,
    /// Tracks asked for that the USB won't have.
    skipped: Vec<Skipped>,
}

#[derive(Serialize)]
struct Skipped {
    hash: String,
    reason: SkipReason,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum SkipReason {
    NotInLibrary,
    NotAnalyzed,
}

/// What `GET /exports/{id}` answers once it is ready. Kept on disk as it is
/// sent, so it survives a restart.
#[derive(Serialize)]
struct Ready<'a> {
    state: &'static str,
    #[serde(flatten)]
    export: &'a CreateExportResponse,
}

const STATUS: &str = "status.json";

async fn create_export(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<CreateExport>,
) -> ApiResult<Response> {
    let playlists = match (req.playlist_ids, req.playlists) {
        (Some(ids), None) => server_playlists(&st, &user, &ids).await?,
        (None, Some(explicit)) => explicit_playlists(explicit)?,
        _ => {
            return Err(ExportError::BadRequest(
                "send either playlist_ids or playlists".into(),
            ))
        }
    };
    if playlists.is_empty() {
        return Err(ExportError::BadRequest("no playlists selected".into()));
    }

    let kept = kept_tracks(&req.keep, req.stick_pdb.as_deref()).await?;
    // A kept track only through `keep`: the client has to know it is there.
    for member in playlists.iter().flat_map(|p| &p.hashes) {
        if let Some(id) = kept_id(member) {
            if !kept.iter().any(|k| k.id == id) {
                return Err(ExportError::BadRequest(format!(
                    "{member} is not among the tracks kept"
                )));
            }
        }
    }

    // Only the caller's own, analysed tracks: the rest can't be exported, and
    // the client has to be able to say which and why.
    let wanted: BTreeSet<String> = playlists
        .iter()
        .flat_map(|p| p.hashes.clone())
        .filter(|h| kept_id(h).is_none())
        .collect();
    let wanted: Vec<String> = wanted.into_iter().collect();
    let owned = st.meta.tracks_by_hash(user.id, &wanted).await?;
    let mut locations: HashMap<String, String> = owned
        .into_iter()
        .map(|t| (t.hash, t.raw_location))
        .collect();
    let mut skipped = Vec::new();
    let mut exported = BTreeSet::new();
    for hash in wanted {
        let reason = if !locations.contains_key(&hash) {
            SkipReason::NotInLibrary
        } else if !st.artifacts.exists(&hash) {
            SkipReason::NotAnalyzed
        } else {
            exported.insert(hash);
            continue;
        };
        skipped.push(Skipped { hash, reason });
    }
    if exported.is_empty() && kept.is_empty() {
        return Err(ExportError::BadRequest(
            "no analyzed tracks to export".into(),
        ));
    }

    let track_ids = assign_ids(&exported, &req.track_ids)?;
    let exported: Vec<String> = exported.into_iter().collect();
    let mut marks = st.meta.marks_by_hash(user.id, &exported).await?;
    let tracks: Vec<ExportTrack> = track_ids
        .iter()
        .filter_map(|(hash, id)| {
            Some(ExportTrack {
                id: *id,
                raw_location: locations.remove(hash)?,
                hash: hash.clone(),
                marks: marks.remove(hash).map(to_export).unwrap_or_default(),
            })
        })
        .collect();

    let job = Job {
        id: Uuid::new_v4(),
        owner: user.id,
        tracks,
        kept,
        playlists,
        profile: req.profile_name.unwrap_or_else(|| "bvault".to_string()),
        track_ids,
        skipped,
    };
    if !req.background {
        return Ok(Json(run(&st, job).await?).into_response());
    }

    let (id, owner) = (job.id, job.owner);
    let (done, total) = (0, job.tracks.len());
    st.builds.set(id, owner, Progress::Building { done, total });
    tokio::spawn(async move {
        match run(&st, job).await {
            Ok(_) => st.builds.finish(id),
            Err(e) => {
                // Turned into a response only for it to be logged like the rest.
                let _ = e.into_response();
                st.builds.set(id, owner, Progress::Failed);
            }
        }
    });
    let body = Json(serde_json::json!({ "export_id": id }));
    Ok((StatusCode::ACCEPTED, body).into_response())
}

fn to_export(marks: bvault_meta::Marks) -> Marks {
    let cues = marks.cues.into_iter().map(|cue| CuePoint {
        hot_cue: cue.slot,
        time_ms: cue.time_ms,
        comment: Some(cue.name),
        color: HotCueColor::from_code(cue.color),
        ..Default::default()
    });
    Marks {
        grid: marks.grid.map(|grid| (grid.bpm, grid.downbeat_ms)),
        cues: cues.collect(),
    }
}

/// The tracks of `stick_pdb` that `keep` names, as they are there.
async fn kept_tracks(keep: &[u32], stick_pdb: Option<&str>) -> ApiResult<Vec<KeptTrack>> {
    if keep.is_empty() {
        return Ok(Vec::new());
    }
    let pdb = stick_pdb
        .and_then(|b64| BASE64_STANDARD.decode(b64).ok())
        .ok_or_else(|| ExportError::BadRequest("keep needs the stick's export.pdb".into()))?;
    let all = tokio::task::spawn_blocking(move || read_kept(&pdb))
        .await
        .map_err(|e| ExportError::Internal(format!("reading the stick panicked: {e}")))?
        .map_err(|e| ExportError::BadRequest(e.to_string()))?;
    let keep: HashSet<u32> = keep.iter().copied().collect();
    let kept: Vec<KeptTrack> = all.into_iter().filter(|k| keep.contains(&k.id)).collect();
    if kept.len() != keep.len() {
        return Err(ExportError::BadRequest(
            "keep names a track the stick doesn't have".into(),
        ));
    }
    Ok(kept)
}

/// An export ready to be built.
struct Job {
    id: Uuid,
    owner: Uuid,
    tracks: Vec<ExportTrack>,
    kept: Vec<KeptTrack>,
    playlists: Vec<PlaylistInput>,
    profile: String,
    track_ids: BTreeMap<String, u32>,
    skipped: Vec<Skipped>,
}

async fn run(st: &AppState, job: Job) -> ApiResult<CreateExportResponse> {
    let dir = st.config.staging_root.join(job.id.to_string());
    let built = build(st, &dir, job).await;
    if built.is_err() {
        // Nobody will ever ask for it; don't leave it for the sweeper.
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
    built
}

async fn export_status(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Response> {
    if let Some(progress) = st.builds.get(id, user.id) {
        return Ok(Json(progress).into_response());
    }
    serve_record(&st, &user, id, STATUS).await
}

/// The caller's playlists with their current content. Ids that aren't theirs
/// are ignored.
async fn server_playlists(
    st: &AppState,
    user: &AuthUser,
    ids: &[Uuid],
) -> ApiResult<Vec<PlaylistInput>> {
    let mut playlists = Vec::new();
    // Each once, however many times it was asked for.
    for id in ids.iter().collect::<BTreeSet<_>>() {
        if let Some(pl) = st.meta.get_playlist(user.id, *id).await? {
            playlists.push(PlaylistInput {
                name: pl.name,
                hashes: st.meta.playlist_hashes(user.id, *id).await?,
            });
        }
    }
    Ok(playlists)
}

/// Content spelled out by the client. A name is all a player shows of a
/// playlist, so it has to be there and tell it apart.
fn explicit_playlists(explicit: Vec<ExplicitPlaylist>) -> ApiResult<Vec<PlaylistInput>> {
    let mut names = HashSet::new();
    let mut playlists = Vec::with_capacity(explicit.len());
    for playlist in explicit {
        let name = playlist.name.trim().to_string();
        if name.is_empty() {
            return Err(ExportError::BadRequest("a playlist has no name".into()));
        }
        if !names.insert(name.clone()) {
            return Err(ExportError::BadRequest(format!(
                "two playlists are called '{name}'"
            )));
        }
        let mut seen = HashSet::new();
        let hashes = playlist.hashes.into_iter();
        playlists.push(PlaylistInput {
            name,
            hashes: hashes.filter(|h| seen.insert(h.clone())).collect(),
        });
    }
    Ok(playlists)
}

/// Render the export into `dir`, with the records the other routes need.
async fn build(st: &AppState, dir: &std::path::Path, job: Job) -> ApiResult<CreateExportResponse> {
    let tree = dir.join("tree");
    let Job {
        id,
        owner,
        tracks,
        kept,
        playlists,
        profile,
        track_ids,
        skipped,
    } = job;

    // build_export is CPU/FS-blocking (SQLCipher, file writes) → blocking thread.
    let build_state = st.clone();
    let (manifest, raw_sources) = tokio::task::spawn_blocking(
        move || -> Result<(Manifest, HashMap<String, String>), bvault_export::Error> {
            let input = ExportInput {
                tracks: &tracks,
                playlists: &playlists,
                kept: &kept,
                profile_name: &profile,
            };
            let total = tracks.len();
            let on_track = |done| {
                // Only the ones somebody can ask about.
                if build_state.builds.get(id, owner).is_some() {
                    let progress = Progress::Building { done, total };
                    build_state.builds.set(id, owner, progress);
                }
            };
            let manifest = build_export(
                &input,
                &build_state.artifacts,
                &build_state.raw,
                &tree,
                &on_track,
            )?;

            // Server-side resolver: usb_path -> raw_location for audio entries, so
            // the client never learns internal store paths.
            let loc: HashMap<&str, &str> = tracks
                .iter()
                .map(|t| (t.hash.as_str(), t.raw_location.as_str()))
                .collect();
            let mut raw_sources = HashMap::new();
            for e in &manifest.entries {
                if let Source::Raw { hash } = &e.source {
                    if let Some(l) = loc.get(hash.as_str()) {
                        raw_sources.insert(e.usb_path.clone(), l.to_string());
                    }
                }
            }
            Ok((manifest, raw_sources))
        },
    )
    .await
    .map_err(|e| ExportError::Internal(format!("build task panicked: {e}")))??;

    // The owner marker goes last: it is what makes the export visible to the
    // routes below.
    let export = CreateExportResponse {
        export_id: id,
        manifest,
        track_ids,
        skipped,
    };
    let status = Ready {
        state: "ready",
        export: &export,
    };
    for (name, bytes) in [
        (MANIFEST, json(&export.manifest)?),
        ("sources.json", json(&raw_sources)?),
        (STATUS, json(&status)?),
        (OWNER, owner.to_string().into_bytes()),
    ] {
        tokio::fs::write(dir.join(name), bytes)
            .await
            .map_err(|e| ExportError::Internal(e.to_string()))?;
    }
    Ok(export)
}

fn json(value: &impl Serialize) -> ApiResult<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| ExportError::Internal(e.to_string()))
}

#[derive(Serialize)]
struct Inspection {
    tracks: Vec<InspectedTrack>,
    playlists: Vec<InspectedPlaylist>,
}

#[derive(Serialize)]
struct InspectedTrack {
    id: u32,
    path: String,
    title: String,
    /// Set when it is one of the caller's tracks, written by an export of ours.
    hash: Option<String>,
    /// Its analysis file and cover on the stick: those of a track another program
    /// put there must survive every export, see `keep`.
    analyze_path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    artwork: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    artist: String,
}

#[derive(Serialize)]
struct InspectedPlaylist {
    id: u32,
    name: String,
    track_ids: Vec<u32>,
}

/// What a USB holds, from its `export.pdb`: for sticks the client has no record
/// of, like those written by the CLI or by rekordbox.
async fn inspect(
    user: AuthUser,
    State(st): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> ApiResult<Json<Inspection>> {
    let body = body.map_err(|e| match e.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ExportError::TooLarge,
        _ => ExportError::BadRequest("the file did not arrive whole".into()),
    })?;
    let (content, rows) = tokio::task::spawn_blocking(move || {
        Ok::<_, bvault_export::Error>((read_pdb(&body)?, read_kept(&body)?))
    })
    .await
    .map_err(|e| ExportError::Internal(format!("inspect task panicked: {e}")))?
    .map_err(|e| ExportError::BadRequest(e.to_string()))?;
    let mut rows: HashMap<u32, KeptTrack> = rows.into_iter().map(|k| (k.id, k)).collect();

    let hashes: Vec<String> = content
        .tracks
        .iter()
        .filter_map(|t| exported_hash(&t.path))
        .map(str::to_string)
        .collect();
    let owned = st.meta.tracks_by_hash(user.id, &hashes).await?;
    let owned: HashSet<String> = owned.into_iter().map(|t| t.hash).collect();

    let tracks = content.tracks.into_iter().map(|t| {
        let row = rows.remove(&t.id);
        InspectedTrack {
            id: t.id,
            hash: exported_hash(&t.path)
                .filter(|h| owned.contains(*h))
                .map(str::to_string),
            path: t.path,
            title: t.title,
            analyze_path: row
                .as_ref()
                .map(|r| r.analyze_path.clone())
                .unwrap_or_default(),
            artwork: row
                .as_ref()
                .map(|r| r.links.artwork.clone())
                .unwrap_or_default(),
            artist: row.map(|r| r.links.artist).unwrap_or_default(),
        }
    });
    let playlists = content.playlists.into_iter().map(|p| InspectedPlaylist {
        id: p.id,
        name: p.name,
        track_ids: p.track_ids,
    });
    Ok(Json(Inspection {
        tracks: tracks.collect(),
        playlists: playlists.collect(),
    }))
}

/// The track's hash, if its path on the USB is one of ours: `/Contents/{hash}.{ext}`.
fn exported_hash(path: &str) -> Option<&str> {
    let (hash, _ext) = path.strip_prefix("/Contents/")?.split_once('.')?;
    let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    (hash.len() == 16 && hash.bytes().all(hex)).then_some(hash)
}

const MANIFEST: &str = "manifest.json";

async fn get_manifest(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Response> {
    serve_record(&st, &user, id, MANIFEST).await
}

/// One of the JSON files kept along with an export, as it is.
async fn serve_record(st: &AppState, user: &AuthUser, id: Uuid, name: &str) -> ApiResult<Response> {
    let dir = st.config.staging_root.join(id.to_string());
    assert_owner(&dir, user).await?;
    staging::touch(&dir);
    let bytes = tokio::fs::read(dir.join(name))
        .await
        .map_err(|_| ExportError::NotFound)?;
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}

async fn serve_file(
    user: AuthUser,
    State(st): State<AppState>,
    Path((id, usb_path)): Path<(Uuid, String)>,
) -> ApiResult<Response> {
    let dir = st.config.staging_root.join(id.to_string());
    if !dir.is_dir() {
        return Err(ExportError::NotFound);
    }
    assert_owner(&dir, &user).await?;
    staging::touch(&dir);

    // Audio? (present in the server-side resolver) → stream from the music store.
    let sources: HashMap<String, String> = {
        let bytes = tokio::fs::read(dir.join("sources.json"))
            .await
            .map_err(|_| ExportError::NotFound)?;
        serde_json::from_slice(&bytes).map_err(|e| ExportError::Internal(e.to_string()))?
    };
    if let Some(location) = sources.get(&usb_path) {
        let path = st
            .raw
            .resolve(location)
            .map_err(|_| ExportError::NotFound)?;
        return stream_path(path).await;
    }

    // Otherwise a rendered file in staging. Guard against path traversal.
    guard_relative(&usb_path)?;
    let path = dir.join("tree").join(&usb_path);
    if !path.is_file() {
        return Err(ExportError::NotFound);
    }
    stream_path(path).await
}

async fn delete_export(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let dir = st.config.staging_root.join(id.to_string());
    if dir.is_dir() {
        assert_owner(&dir, &user).await?;
        tokio::fs::remove_dir_all(&dir)
            .await
            .map_err(|e| ExportError::Internal(e.to_string()))?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Full-file stream (no Range — transfer resumes at file granularity, not bytes).
async fn stream_path(path: PathBuf) -> ApiResult<Response> {
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| ExportError::NotFound)?;
    let size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let body = Body::from_stream(ReaderStream::new(file));
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_LENGTH, size.to_string()),
        ],
        body,
    )
        .into_response())
}

/// Reject anything that could escape the staging tree.
fn guard_relative(p: &str) -> ApiResult<()> {
    let bad = p.is_empty()
        || p.starts_with('/')
        || p.split('/').any(|c| c.is_empty() || c == ".." || c == ".");
    if bad {
        return Err(ExportError::BadRequest("invalid path".into()));
    }
    Ok(())
}
