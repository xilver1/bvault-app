//! A track's sound and its picture: the original file, in ranges so a player can
//! seek without downloading what it skips, and a waveform small enough for a phone.

use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use tower_http::services::ServeFile;

use crate::error::{ApiResult, GatewayError};
use crate::routes::AuthUser;
use crate::state::AppState;

/// A hash names one content forever, so clients may keep what they got.
const IMMUTABLE: &str = "private, max-age=31536000, immutable";

pub async fn raw(
    user: AuthUser,
    State(st): State<AppState>,
    Path(hash): Path<String>,
    request: Request,
) -> ApiResult<Response> {
    let track = st
        .meta
        .get_track_by_hash(user.id, &hash)
        .await?
        .ok_or(GatewayError::NotFound)?;
    let path = st
        .raw
        .resolve(&track.raw_location)
        .map_err(|e| GatewayError::Internal(e.to_string()))?;

    let content_type = content_type(&track.raw_location);
    let mut response = ServeFile::new(path)
        .try_call(request)
        .await
        .map_err(|e| GatewayError::Internal(e.to_string()))?
        .into_response();
    let etag = HeaderValue::from_str(&format!("\"{hash}\""))
        .map_err(|e| GatewayError::Internal(e.to_string()))?;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE));
    headers.insert(header::ETAG, etag);
    Ok(response)
}

fn content_type(location: &str) -> &'static str {
    let extension = location.rsplit('.').next().unwrap_or_default();
    match extension.to_ascii_lowercase().as_str() {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "aif" | "aiff" => "audio/aiff",
        "m4a" | "mp4" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "opus" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

/// Columns in a [`Waveform`]: about one per pixel-wide bar on any phone.
const COLUMNS: usize = 400;

/// The whole track at a glance. Four equally long series, 0 to 127, one value per
/// column: the loudness, and how much of it is bass, mids and highs.
#[derive(Serialize, Default, PartialEq, Debug)]
pub struct Waveform {
    height: Vec<u8>,
    low: Vec<u8>,
    mid: Vec<u8>,
    high: Vec<u8>,
}

/// The part of `analysis.json` this needs, in the analyzer's CDJ colour names.
#[derive(Deserialize)]
struct Analysis {
    waveform: Waveforms,
}
#[derive(Deserialize)]
struct Waveforms {
    color_preview: Preview,
}
#[derive(Deserialize)]
struct Preview {
    columns: Vec<Column>,
}
#[derive(Deserialize)]
struct Column {
    height: u8,
    red: u8,
    green: u8,
    blue2: u8,
}

pub async fn waveform(
    user: AuthUser,
    State(st): State<AppState>,
    Path(hash): Path<String>,
) -> ApiResult<impl IntoResponse> {
    st.meta
        .get_track_by_hash(user.id, &hash)
        .await?
        .ok_or(GatewayError::NotFound)?;
    // A couple of megabytes to read and parse: not on the async thread.
    let waveform = tokio::task::spawn_blocking(move || {
        // Not analyzed yet, or never will be.
        let bytes = st
            .artifacts
            .get(&hash, "analysis.json")
            .map_err(|_| GatewayError::NotFound)?;
        serde_json::from_slice::<Analysis>(&bytes)
            .map(|analysis| reduce(&analysis.waveform.color_preview.columns))
            .map_err(|e| GatewayError::Internal(format!("analysis of {hash}: {e}")))
    })
    .await
    .map_err(|e| GatewayError::Internal(e.to_string()))??;
    Ok(([(header::CACHE_CONTROL, IMMUTABLE)], Json(waveform)))
}

/// Peaks for the loudness, so a short hit stays visible; averages for the bands.
fn reduce(columns: &[Column]) -> Waveform {
    let count = columns.len().min(COLUMNS);
    let mut out = Waveform::default();
    for i in 0..count {
        let group = &columns[i * columns.len() / count..(i + 1) * columns.len() / count];
        let mean = |band: fn(&Column) -> u8| {
            (group.iter().map(|c| band(c) as usize).sum::<usize>() / group.len()) as u8
        };
        out.height
            .push(group.iter().map(|c| c.height).max().unwrap_or(0));
        out.low.push(mean(|c| c.red));
        out.mid.push(mean(|c| c.green));
        out.high.push(mean(|c| c.blue2));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns(heights: impl IntoIterator<Item = u8>) -> Vec<Column> {
        heights
            .into_iter()
            .map(|height| Column {
                height,
                red: height,
                green: 10,
                blue2: 0,
            })
            .collect()
    }

    #[test]
    fn reducing_keeps_peaks_and_averages_bands() {
        let mut heights = vec![0; 1200];
        heights[4] = 120; // second group of three
        let reduced = reduce(&columns(heights));
        assert_eq!(reduced.height.len(), COLUMNS);
        assert_eq!(reduced.height[..3], [0, 120, 0]);
        assert_eq!(reduced.low[..3], [0, 40, 0]);
        assert!(reduced.mid.iter().all(|v| *v == 10));
    }

    #[test]
    fn reducing_never_invents_columns() {
        assert_eq!(reduce(&columns([1, 2, 3])).height, [1, 2, 3]);
        assert_eq!(reduce(&[]), Waveform::default());
    }
}
