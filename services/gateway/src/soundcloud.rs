//! SoundCloud with each user's own account (Android milestone M25): the session
//! the app hands over, the lists and searches yt-dlp-ingest reads with it, and the
//! turns to ask for original files without SoundCloud cutting the account off.

use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{ApiResult, GatewayError};
use crate::routes::{AuthUser, InternalAuth};
use crate::state::AppState;
use crate::youtube;

/// SoundCloud hands an account 10 original files in a row and then refuses for
/// under a minute; one every 7.5 s (8 a minute) never tripped it (2026-12-29).
const ORIGINAL_SPACING: Duration = Duration::from_millis(7500);

// ---- the session --------------------------------------------------------------

#[derive(Serialize, Deserialize)]
pub struct Session {
    /// The `oauth_token` cookie of soundcloud.com, the only part yt-dlp needs.
    token: String,
}

/// An `oauth_token` is a few hundred printable characters with no spaces; anything
/// else is not one, and must not reach a cookies file.
fn plausible(token: &str) -> bool {
    (20..=4096).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic() && b != b';')
}

/// The app, right after the user signed in in its window.
pub async fn set_session(
    user: AuthUser,
    State(st): State<AppState>,
    Json(session): Json<Session>,
) -> ApiResult<StatusCode> {
    if user.session.is_none() {
        return Err(GatewayError::Unauthorized); // only the user signs in
    }
    let token = session.token.trim().trim_start_matches("OAuth ");
    if !plausible(token) {
        return Err(GatewayError::BadRequest("not a SoundCloud session".into()));
    }
    let ciphertext = bvault_auth::encrypt_cookie(token, &st.config.cookie_encryption_key)
        .map_err(|e| GatewayError::Internal(format!("Failed to encrypt the session: {e}")))?;
    st.meta
        .set_soundcloud_token(user.id, Some(&ciphertext))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_session(user: AuthUser, State(st): State<AppState>) -> ApiResult<StatusCode> {
    st.meta.set_soundcloud_token(user.id, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub struct Status {
    /// `missing`, `expired` or `ok`.
    status: &'static str,
}

pub async fn status(user: AuthUser, State(st): State<AppState>) -> ApiResult<Json<Status>> {
    let status = match st.meta.soundcloud_state(user.id).await? {
        (false, _) => "missing",
        (true, true) => "expired",
        (true, false) => "ok",
    };
    Ok(Json(Status { status }))
}

/// For yt-dlp-ingest only: a stolen BeatVault session must not become a stolen
/// SoundCloud account.
pub async fn get_session(
    _internal: InternalAuth,
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<Session>> {
    let ciphertext = st
        .meta
        .soundcloud_token(user.id)
        .await?
        .ok_or(GatewayError::NotFound)?;
    let token = bvault_auth::decrypt_cookie(&ciphertext, &st.config.cookie_encryption_key)
        .map_err(|e| GatewayError::Internal(format!("Failed to decrypt the session: {e}")))?;
    Ok(Json(Session { token }))
}

/// yt-dlp-ingest found that SoundCloud no longer accepts the session.
pub async fn expire_session(
    _internal: InternalAuth,
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<StatusCode> {
    st.meta.expire_soundcloud_token(user.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub struct Turn {
    /// Not before this may the original file be asked for.
    at: DateTime<Utc>,
}

/// yt-dlp-ingest, before asking for an original file. Every pod books here, so
/// the account stays under SoundCloud's limit however many download at once.
pub async fn original_turn(
    _internal: InternalAuth,
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<Turn>> {
    let at = st
        .meta
        .book_soundcloud_original(user.id, ORIGINAL_SPACING)
        .await?;
    Ok(Json(Turn { at }))
}

// ---- what the account can see ----------------------------------------------------

/// One track, and what downloading it would give.
#[derive(Serialize, Deserialize)]
pub struct Track {
    url: String,
    title: String,
    artist: Option<String>,
    duration_seconds: Option<f64>,
    artwork_url: Option<String>,
    /// `original`, `aac_160`, `low` (AAC 96, MP3 128), `drm`, `preview` (Go+, 30 s)
    /// or `blocked` (not in this country).
    quality: String,
    /// Where its author offers it outside SoundCloud, such as Hypeddit.
    external_download: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Tracks {
    tracks: Vec<Track>,
    /// Pass back as `next` for the following page; absent on the last.
    next: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct PlaylistSummary {
    title: String,
    url: String,
    /// `own`, `liked` or `for_you` (made by SoundCloud for the user).
    kind: String,
    track_count: Option<u32>,
    artwork_url: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Playlist {
    title: String,
    url: String,
    tracks: Vec<Track>,
}

#[derive(Deserialize)]
pub struct PageQuery {
    next: Option<String>,
}

#[derive(Deserialize)]
pub struct SearchQuery {
    q: String,
    next: Option<String>,
}

#[derive(Deserialize)]
pub struct UrlQuery {
    url: String,
}

fn with_next(
    mut params: Vec<(&'static str, String)>,
    next: Option<String>,
) -> Vec<(&'static str, String)> {
    if let Some(next) = next {
        params.push(("next", next));
    }
    params
}

pub async fn likes(
    user: AuthUser,
    State(st): State<AppState>,
    Query(query): Query<PageQuery>,
) -> ApiResult<Json<Tracks>> {
    ask(
        &st,
        &user,
        "/soundcloud/likes",
        &with_next(vec![], query.next),
    )
    .await
}

pub async fn playlists(
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<Vec<PlaylistSummary>>> {
    ask(&st, &user, "/soundcloud/playlists", &[]).await
}

pub async fn playlist(
    user: AuthUser,
    State(st): State<AppState>,
    Query(query): Query<UrlQuery>,
) -> ApiResult<Json<Playlist>> {
    ask(&st, &user, "/soundcloud/playlist", &[("url", query.url)]).await
}

pub async fn search(
    user: AuthUser,
    State(st): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Tracks>> {
    if query.q.trim().is_empty() || query.q.len() > 300 {
        return Err(GatewayError::BadRequest("say what to look for".into()));
    }
    let params = with_next(vec![("q", query.q)], query.next);
    ask(&st, &user, "/soundcloud/search", &params).await
}

/// Ask yt-dlp-ingest, which reads with the user's session. Without one there is
/// nothing to ask; with one SoundCloud refuses, the app is told to sign in again.
async fn ask<T: DeserializeOwned>(
    st: &AppState,
    user: &AuthUser,
    route: &'static str,
    params: &[(&str, String)],
) -> ApiResult<Json<T>> {
    match st.meta.soundcloud_state(user.id).await? {
        (true, false) => {}
        _ => return Err(GatewayError::SoundcloudSignIn),
    }
    match youtube::ask(st, user, route, params).await {
        Ok(answer) => Ok(Json(answer)),
        Err(GatewayError::YoutubeSignIn) => {
            st.meta.expire_soundcloud_token(user.id).await?;
            Err(GatewayError::SoundcloudSignIn)
        }
        Err(e) => Err(e),
    }
}

// ---- which links may be downloaded ------------------------------------------------

/// A single SoundCloud track's page, as the app sends it: not a set, a profile or
/// anything else yt-dlp would turn into many downloads.
pub fn is_track(url: &str) -> bool {
    let Some(path) = url
        .strip_prefix("https://soundcloud.com/")
        .or_else(|| url.strip_prefix("https://m.soundcloud.com/"))
    else {
        return false;
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    let slug = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    match parts.as_slice() {
        // artist/track, or artist/track/secret-token for a private one
        [artist, track] | [artist, track, _] => {
            slug(artist)
                && slug(track)
                && !matches!(
                    *track,
                    "sets"
                        | "likes"
                        | "reposts"
                        | "tracks"
                        | "albums"
                        | "popular-tracks"
                        | "spotlight"
                        | "comments"
                )
                && parts.get(2).is_none_or(|t| t.starts_with("s-") && slug(t))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_track_page_is_a_track() {
        assert!(is_track("https://soundcloud.com/some-artist/a-track"));
        assert!(is_track("https://m.soundcloud.com/some_artist/a-track-2"));
        assert!(is_track(
            "https://soundcloud.com/some-artist/a-track/s-AbC123"
        ));
        assert!(is_track(
            "https://soundcloud.com/some-artist/a-track?in=x/sets/y"
        ));
        assert!(!is_track("https://soundcloud.com/some-artist"));
        assert!(!is_track("https://soundcloud.com/some-artist/sets/a-set"));
        assert!(!is_track("https://soundcloud.com/some-artist/likes"));
        assert!(!is_track(
            "https://soundcloud.com/some-artist/a-track/other"
        ));
        assert!(!is_track("http://soundcloud.com/some-artist/a-track"));
        assert!(!is_track("https://soundcloud.com.evil.example/a/b"));
        assert!(!is_track("https://api-v2.soundcloud.com/tracks/1"));
    }

    #[test]
    fn a_session_is_a_token_and_nothing_else() {
        assert!(plausible(&"a".repeat(862)));
        assert!(!plausible("short"));
        assert!(!plausible(&format!("{}\n.soundcloud.com", "a".repeat(40))));
        assert!(!plausible(&format!("{}; other=1", "a".repeat(40))));
        assert!(!plausible(&"a".repeat(5000)));
    }
}
