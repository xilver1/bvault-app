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
/// column: the loudness, and bass, mids and highs, each against its own level in the
/// rest of the track. That is what makes a breakdown or a drop stand out.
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
    duration_secs: f64,
    sample_rate: u32,
    waveform: Waveforms,
}
#[derive(Deserialize)]
struct Waveforms {
    color_preview: Preview,
    detail: Detail,
}
#[derive(Deserialize)]
struct Detail {
    entries: Vec<Entry>,
}
/// A 150th of a second. The preview has a height too, but it is clipped in loud music.
/// Red, green and blue are bass, mids and highs, from 0 to 7; the height goes to 31.
#[derive(Deserialize, Clone, Copy, Default)]
#[serde(default)]
struct Entry {
    red: u8,
    green: u8,
    blue: u8,
    height: u8,
}

impl Entry {
    /// Packed as rekordbox does: three bits for each colour and five for the height.
    fn packed(self) -> [u8; 2] {
        let [red, green, blue] = [self.red, self.green, self.blue].map(|v| u16::from(v & 7));
        let height = u16::from(self.height & 31);
        (red << 13 | green << 10 | blue << 7 | height << 2).to_be_bytes()
    }
}
#[derive(Deserialize)]
struct Preview {
    columns: Vec<Column>,
}
#[derive(Deserialize, Clone, Copy, Default)]
struct Column {
    red: u8,
    green: u8,
    blue2: u8,
}

pub async fn waveform(
    user: AuthUser,
    State(st): State<AppState>,
    Path(hash): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let waveform = from_analysis(st, user, hash, |a| reduce(&a.waveform)).await?;
    Ok(([(header::CACHE_CONTROL, IMMUTABLE)], Json(waveform)))
}

/// The whole track at 150 columns per second, two bytes each: see [`Entry::packed`].
/// Enough to zoom in to a single beat, and 150 KB for eight minutes.
pub async fn detail(
    user: AuthUser,
    State(st): State<AppState>,
    Path(hash): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let columns = from_analysis(st, user, hash, |analysis| {
        let entries = analysis.waveform.detail.entries.iter();
        entries.flat_map(|e| e.packed()).collect::<Vec<u8>>()
    })
    .await?;
    let headers = [
        (header::CACHE_CONTROL, IMMUTABLE),
        (header::CONTENT_TYPE, "application/octet-stream"),
    ];
    Ok((headers, columns))
}

/// What `read` makes of the analysis of one of the user's tracks.
async fn from_analysis<T: Send + 'static>(
    st: AppState,
    user: AuthUser,
    hash: String,
    read: impl FnOnce(&Analysis) -> T + Send + 'static,
) -> ApiResult<T> {
    st.meta
        .get_track_by_hash(user.id, &hash)
        .await?
        .ok_or(GatewayError::NotFound)?;
    // A couple of megabytes to read and parse: not on the async thread.
    tokio::task::spawn_blocking(move || {
        // Not analyzed yet, or never will be.
        let revision = st.artifacts.revision(&hash).unwrap_or_default();
        let bytes = st
            .artifacts
            .get(&hash, "analysis.json")
            .map_err(|_| GatewayError::NotFound)?;
        serde_json::from_slice::<Analysis>(&bytes)
            .map(|mut analysis| {
                if revision < 2 {
                    analysis.realign();
                }
                read(&analysis)
            })
            .map_err(|e| GatewayError::Internal(format!("analysis of {hash}: {e}")))
    })
    .await
    .map_err(|e| GatewayError::Internal(e.to_string()))?
}

impl Analysis {
    /// The first analyzer looked only at this many samples. In longer tracks it
    /// stretched the preview over the whole length, and put the detail's missing part
    /// at the start. Put each where it sounds; what it never saw stays silent.
    fn realign(&mut self) {
        const SEEN: f64 = 12_500_000.0;
        let seen = SEEN / (self.duration_secs * f64::from(self.sample_rate));
        if seen >= 1.0 {
            return;
        }
        let entries = &mut self.waveform.detail.entries;
        let missing = entries.len() - (entries.len() as f64 * seen) as usize;
        entries.rotate_left(missing);

        let columns = &mut self.waveform.color_preview.columns;
        *columns = (0..columns.len())
            .map(|i| columns.get((i as f64 / seen) as usize).copied())
            .map(Option::unwrap_or_default)
            .collect();
    }
}

fn reduce(waveforms: &Waveforms) -> Waveform {
    let heights: Vec<u8> = waveforms.detail.entries.iter().map(|e| e.height).collect();
    let columns = &waveforms.color_preview.columns;
    let band = |of: fn(&Column) -> u8| {
        let values: Vec<u8> = columns.iter().map(of).collect();
        scale(&means(&values, COLUMNS.min(heights.len())))
    };
    Waveform {
        height: scale(&means(&heights, COLUMNS.min(columns.len()))),
        low: band(|c| c.red),
        mid: band(|c| c.green),
        high: band(|c| c.blue2),
    }
}

/// `values` in at most `count` equal groups, averaged.
fn means(values: &[u8], count: usize) -> Vec<f32> {
    let count = count.min(values.len());
    (0..count)
        .map(|i| {
            let group = &values[i * values.len() / count..(i + 1) * values.len() / count];
            group.iter().map(|v| f32::from(*v)).sum::<f32>() / group.len() as f32
        })
        .collect()
}

/// To 0..=127, where the top is the 95th percentile: one loud moment doesn't flatten
/// the rest.
fn scale(values: &[f32]) -> Vec<u8> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f32::total_cmp);
    let top = sorted
        .get(sorted.len() * 95 / 100)
        .copied()
        .unwrap_or(0.0)
        .max(0.1);
    values
        .iter()
        .map(|v| (v / top * 127.0).min(127.0) as u8)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waveforms(entries: Vec<u8>, columns: Vec<u8>) -> Waveforms {
        Waveforms {
            detail: Detail {
                entries: entries
                    .into_iter()
                    .map(|height| Entry {
                        height,
                        ..Default::default()
                    })
                    .collect(),
            },
            color_preview: Preview {
                columns: columns
                    .into_iter()
                    .map(|v| Column {
                        red: 127,
                        green: v,
                        blue2: 0,
                    })
                    .collect(),
            },
        }
    }

    #[test]
    fn shows_the_breakdown_and_which_band_drives_each_part() {
        // Quiet for the second quarter; mids only from half way.
        let entries = (0..4000).map(|i| if (1000..2000).contains(&i) { 5 } else { 20 });
        let columns = (0..1200).map(|i| if i < 600 { 0 } else { 12 });
        let reduced = reduce(&waveforms(entries.collect(), columns.collect()));
        assert_eq!(reduced.height.len(), COLUMNS);
        assert_eq!((reduced.height[50], reduced.height[150]), (127, 31));
        assert_eq!(reduced.low[0], 127);
        assert_eq!((reduced.mid[100], reduced.mid[300]), (0, 127));
        assert!(reduced.high.iter().all(|v| *v == 0));
    }

    #[test]
    fn an_early_analysis_of_a_long_track_is_put_back_in_place() {
        // Ten minutes, of which the first analyzer saw 283 s: loud, then quiet with mids.
        let (seen, total) = (42_517, 90_000);
        let mut entries = vec![0; total - seen];
        entries.extend((0..seen).map(|i| if i < seen / 2 { 20 } else { 5 }));
        let columns = (0..1200).map(|i| if i < 600 { 0 } else { 12 }).collect();
        let mut analysis = Analysis {
            duration_secs: 600.0,
            sample_rate: 44_100,
            waveform: waveforms(entries, columns),
        };
        analysis.realign();
        let reduced = reduce(&analysis.waveform);
        // In columns: it changes at 94 and what was seen ends at 189.
        assert_eq!((reduced.height[0], reduced.height[90]), (127, 127));
        assert_eq!((reduced.height[100], reduced.height[185]), (31, 31));
        assert!(reduced.height[190..].iter().all(|v| *v == 0));
        assert_eq!(
            (reduced.mid[90], reduced.mid[100], reduced.mid[195]),
            (0, 127, 0)
        );

        let mut short = Analysis {
            duration_secs: 60.0,
            sample_rate: 44_100,
            waveform: waveforms(vec![0, 9, 9], vec![1, 2, 3]),
        };
        short.realign();
        assert_eq!(short.waveform.detail.entries[0].height, 0);
    }

    #[test]
    fn the_series_always_match() {
        for (entries, columns) in [(150, 1200), (9000, 3), (0, 1200), (0, 0)] {
            let reduced = reduce(&waveforms(vec![9; entries], vec![9; columns]));
            let size = entries.min(columns).min(COLUMNS);
            for series in [&reduced.height, &reduced.low, &reduced.mid, &reduced.high] {
                assert_eq!(series.len(), size);
            }
        }
    }
}
