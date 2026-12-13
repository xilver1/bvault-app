//! A track's hot cues and beat grid: what its owner changed, and the analysis' own
//! grid to go back to.

use std::fs::File;
use std::path::Path as FilePath;

use axum::extract::{Path, State};
use axum::Json;
use serde::{Deserialize, Serialize};

use bvault_core::{android_lag_ms, HotCueColor, Mp3Header};
use bvault_meta::{Grid, Marks};

use crate::error::{ApiResult, GatewayError};
use crate::routes::AuthUser;
use crate::state::AppState;

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
/// Enough for anything a player's screen has room for.
const MAX_NAME: usize = 64;

#[derive(Serialize)]
pub struct MarksView {
    version: i32,
    #[serde(flatten)]
    marks: Marks,
    /// The analysis' grid. None until the track is analyzed.
    analyzed: Option<Grid>,
    /// Add it to where the app's player is to get the time marks are in.
    player_lag_ms: f64,
}

/// The part of `analysis.json` this needs.
#[derive(Deserialize)]
struct Analysis {
    sample_rate: u32,
    bpm: f64,
    beat_grid: BeatGrid,
}
#[derive(Deserialize)]
struct BeatGrid {
    beats: Vec<Beat>,
}
#[derive(Deserialize)]
struct Beat {
    beat_number: u8,
    time_ms: f64,
}

impl Analysis {
    fn grid(&self) -> Option<Grid> {
        let downbeat = self.beat_grid.beats.iter().find(|b| b.beat_number == 1)?;
        Some(Grid {
            bpm: self.bpm,
            downbeat_ms: downbeat.time_ms,
        })
    }
}

pub async fn get(
    user: AuthUser,
    State(st): State<AppState>,
    Path(hash): Path<String>,
) -> ApiResult<Json<MarksView>> {
    let track = st
        .meta
        .get_track_by_hash(user.id, &hash)
        .await?
        .ok_or(GatewayError::NotFound)?;
    let (version, marks) = st.meta.marks(user.id, &hash).await?;
    // A couple of megabytes to read and parse: not on the async thread.
    let (analyzed, player_lag_ms) = tokio::task::spawn_blocking(move || {
        let analysis = st
            .artifacts
            .get(&hash, "analysis.json")
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Analysis>(&bytes).ok());
        let sample_rate = analysis.as_ref().map_or(44_100, |a| a.sample_rate);
        let lag = st
            .raw
            .resolve(&track.raw_location)
            .map_or(0.0, |path| player_lag_ms(&path, sample_rate));
        (analysis.and_then(|a| a.grid()), lag)
    })
    .await
    .map_err(|e| GatewayError::Internal(e.to_string()))?;
    Ok(Json(MarksView {
        version,
        marks,
        analyzed,
        player_lag_ms,
    }))
}

/// Only MP3s have silence that one program counts and another doesn't.
fn player_lag_ms(path: &FilePath, sample_rate: u32) -> f64 {
    let is_mp3 = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mp3"));
    if !is_mp3 {
        return 0.0;
    }
    let header = File::open(path).and_then(|mut file| Mp3Header::read(&mut file));
    android_lag_ms(header.unwrap_or_default(), sample_rate)
}

#[derive(Deserialize)]
pub struct MarksChange {
    /// The version the change was made on.
    version: i32,
    #[serde(flatten)]
    marks: Marks,
}

#[derive(Serialize)]
pub struct Saved {
    version: i32,
}

pub async fn put(
    user: AuthUser,
    State(st): State<AppState>,
    Path(hash): Path<String>,
    Json(change): Json<MarksChange>,
) -> ApiResult<Json<Saved>> {
    check(&change.marks).map_err(|e| GatewayError::BadRequest(e.into()))?;
    st.meta
        .get_track_by_hash(user.id, &hash)
        .await?
        .ok_or(GatewayError::NotFound)?;
    let version = st
        .meta
        .set_marks(user.id, &hash, change.version, &change.marks)
        .await?
        .ok_or(GatewayError::Outdated)?;
    Ok(Json(Saved { version }))
}

fn check(marks: &Marks) -> Result<(), &'static str> {
    if let Some(grid) = &marks.grid {
        if !(20.0..=500.0).contains(&grid.bpm) {
            return Err("bpm must be between 20 and 500");
        }
        if !(-DAY_MS..=DAY_MS).contains(&grid.downbeat_ms) {
            return Err("downbeat_ms is out of range");
        }
    }
    let mut taken = [false; 9];
    for cue in &marks.cues {
        if !(1..=8).contains(&cue.slot)
            || std::mem::replace(&mut taken[usize::from(cue.slot)], true)
        {
            return Err("slots go from 1 to 8, one cue in each");
        }
        if !(0.0..=DAY_MS).contains(&cue.time_ms) {
            return Err("time_ms is out of range");
        }
        if HotCueColor::from_code(cue.color).is_none() {
            return Err("color is not in rekordbox's palette");
        }
        if cue.name.chars().count() > MAX_NAME {
            return Err("name is too long");
        }
    }
    Ok(())
}
