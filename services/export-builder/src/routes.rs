//! HTTP surface for the stateless reconcile transfer.
//!
//! - `POST /exports` builds the export into staging and returns `{export_id,
//!   manifest}`.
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
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio_util::io::ReaderStream;
use tower_http::trace::TraceLayer;
use uuid::Uuid;

use bvault_export::{
    assign_ids, build_export, read_pdb, ExportInput, ExportTrack, Manifest, PlaylistInput, Source,
};

use crate::error::{ApiResult, ExportError};
use crate::staging::{self, OWNER};
use crate::state::AppState;

/// Largest request body: the `export.pdb` of a stick, or the content of a new
/// export. A database of 10,000 tracks takes about 5 MB.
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
        .route("/exports/{id}", delete(delete_export))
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

async fn create_export(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<CreateExport>,
) -> ApiResult<Json<CreateExportResponse>> {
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

    // Only the caller's own, analysed tracks: the rest can't be exported, and
    // the client has to be able to say which and why.
    let wanted: BTreeSet<String> = playlists.iter().flat_map(|p| p.hashes.clone()).collect();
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
    if exported.is_empty() {
        return Err(ExportError::BadRequest(
            "no analyzed tracks to export".into(),
        ));
    }

    let track_ids = assign_ids(&exported, &req.track_ids)?;
    let tracks: Vec<ExportTrack> = track_ids
        .iter()
        .filter_map(|(hash, id)| {
            Some(ExportTrack {
                id: *id,
                raw_location: locations.remove(hash)?,
                hash: hash.clone(),
            })
        })
        .collect();

    let export_id = Uuid::new_v4();
    let dir = st.config.staging_root.join(export_id.to_string());
    let profile = req.profile_name.unwrap_or_else(|| "bvault".to_string());
    let manifest = match build(&st, &dir, tracks, playlists, profile, &user).await {
        Ok(manifest) => manifest,
        Err(e) => {
            // Nobody will ever ask for it; don't leave it for the sweeper.
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(e);
        }
    };

    Ok(Json(CreateExportResponse {
        export_id,
        manifest,
        track_ids,
        skipped,
    }))
}

/// The caller's playlists with their current content. Ids that aren't theirs
/// are ignored.
async fn server_playlists(
    st: &AppState,
    user: &AuthUser,
    ids: &[Uuid],
) -> ApiResult<Vec<PlaylistInput>> {
    let mut playlists = Vec::new();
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
async fn build(
    st: &AppState,
    dir: &std::path::Path,
    tracks: Vec<ExportTrack>,
    playlists: Vec<PlaylistInput>,
    profile: String,
    user: &AuthUser,
) -> ApiResult<Manifest> {
    let tree = dir.join("tree");

    // build_export is CPU/FS-blocking (SQLCipher, file writes) → blocking thread.
    let build_state = st.clone();
    let (manifest, raw_sources) = tokio::task::spawn_blocking(
        move || -> Result<(Manifest, HashMap<String, String>), bvault_export::Error> {
            let input = ExportInput {
                tracks: &tracks,
                playlists: &playlists,
                profile_name: &profile,
            };
            let manifest = build_export(&input, &build_state.artifacts, &build_state.raw, &tree)?;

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
    let json = serde_json::to_vec(&manifest).map_err(|e| ExportError::Internal(e.to_string()))?;
    let sources =
        serde_json::to_vec(&raw_sources).map_err(|e| ExportError::Internal(e.to_string()))?;
    for (name, bytes) in [
        ("manifest.json", json),
        ("sources.json", sources),
        (OWNER, user.id.to_string().into_bytes()),
    ] {
        tokio::fs::write(dir.join(name), bytes)
            .await
            .map_err(|e| ExportError::Internal(e.to_string()))?;
    }
    Ok(manifest)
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
    let content = tokio::task::spawn_blocking(move || read_pdb(&body))
        .await
        .map_err(|e| ExportError::Internal(format!("inspect task panicked: {e}")))?
        .map_err(|e| ExportError::BadRequest(e.to_string()))?;

    let hashes: Vec<String> = content
        .tracks
        .iter()
        .filter_map(|t| exported_hash(&t.path))
        .map(str::to_string)
        .collect();
    let owned = st.meta.tracks_by_hash(user.id, &hashes).await?;
    let owned: HashSet<String> = owned.into_iter().map(|t| t.hash).collect();

    let tracks = content.tracks.into_iter().map(|t| InspectedTrack {
        id: t.id,
        hash: exported_hash(&t.path)
            .filter(|h| owned.contains(*h))
            .map(str::to_string),
        path: t.path,
        title: t.title,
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

async fn get_manifest(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Response> {
    let dir = st.config.staging_root.join(id.to_string());
    assert_owner(&dir, &user).await?;
    staging::touch(&dir);
    let bytes = tokio::fs::read(dir.join("manifest.json"))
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
