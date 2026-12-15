//! bvault-analysis: pure audio-analysis front-end.
//!
//! Decodes one track and derives the intrinsic, playlist- and
//! export-independent analysis rekordbox needs: BPM, a constant-tempo beat grid,
//! and the three waveforms. The result is a [`TrackAnalysis`] whose
//! **export-time** fields (`id`, `file_path`) are left unset — those are
//! assigned by the export builder when it lays tracks out across a specific USB
//! export. Identity here is the content hash, nothing else.
//!
//! This crate does no directory walking, no caching, and no playlist logic;
//! those belong to the worker and gateway. Feed it bytes, get analysis back.

mod decode;
mod error;
mod quality;
mod scan;
mod tempo;
mod waveform;

pub use decode::{decode, AudioInfo, Metadata, PcmStats};
pub use error::{Error, Result};
pub use tempo::BpmRange;

use std::path::Path;

use symphonia::core::io::MediaSource;
use tracing::info;

use bvault_core::{BeatGrid, TrackAnalysis};

use quality::Spectrum;
use scan::Scan;
use tempo::Beats;

/// When there is no tempo to be found.
const DEFAULT_BPM: f64 = 120.0;

/// Tunables for a single analysis.
#[derive(Debug, Clone, Default)]
pub struct AnalyzeOptions {
    /// BPM octave-folding range.
    pub bpm_range: BpmRange,
}

/// Analyze an already-opened media source.
///
/// `file_size` and `file_hash` are supplied by the caller — the store already
/// knows them, and the hash *is* the identity. `fallback_title` is used only
/// when the stream carries no title tag (pass the ingestion-known name, or
/// `None`).
///
/// The returned [`TrackAnalysis`] has `id == 0` and an empty `file_path`: both
/// are assigned later by the export builder. See the module docs.
pub fn analyze_source(
    source: Box<dyn MediaSource>,
    hint_ext: Option<&str>,
    file_size: u64,
    file_hash: u64,
    fallback_title: Option<&str>,
    opts: &AnalyzeOptions,
) -> Result<TrackAnalysis> {
    let mut scan: Option<Scan> = None;
    let mut spectrum: Option<Spectrum> = None;
    let audio = decode::decode(source, hint_ext, |samples, sample_rate| {
        scan.get_or_insert_with(|| Scan::new(sample_rate))
            .push(samples);
        spectrum
            .get_or_insert_with(|| Spectrum::new(sample_rate))
            .push(samples);
    })?;
    let ticks = scan.map(Scan::finish).unwrap_or_default();
    // What the file says it is: its own average bitrate. Cover art counts too, which
    // only ever makes it say more.
    let kbps = match audio.duration_secs > 0.0 {
        true => (file_size as f64 * 8.0 / audio.duration_secs / 1000.0).round() as u32,
        false => 0,
    };
    let quality = spectrum.map(|spectrum| spectrum.finish(&claims(&audio, kbps)));

    let beats = tempo::detect(&ticks, &opts.bpm_range).unwrap_or(Beats {
        bpm: DEFAULT_BPM,
        first_ms: 0.0,
        first_in_bar: 1,
    });
    let bpm = beats.bpm;
    let beat_grid = BeatGrid::constant_tempo(bpm, beats.first_ms, audio.duration_secs * 1000.0)
        .starting_at(beats.first_in_bar);
    let waveform = waveform::draw(&ticks);

    // Metadata fallbacks live here, not in the decoder: the decoder reports what
    // the tags say; the caller decides what "unknown" should read as.
    let title = audio
        .metadata
        .title
        .or_else(|| fallback_title.map(str::to_string))
        .unwrap_or_else(|| "Unknown Title".to_string());
    let artist = audio
        .metadata
        .artist
        .unwrap_or_else(|| "Unknown Artist".to_string());

    info!(
        bpm,
        duration = audio.duration_secs,
        ?quality,
        "analyzed track"
    );

    Ok(TrackAnalysis {
        // Export-time fields — assigned by the export builder, not here.
        id: 0,
        file_path: String::new(),

        title,
        artist,
        album: audio.metadata.album,
        genre: audio.metadata.genre,
        label: None,
        duration_secs: audio.duration_secs,
        sample_rate: audio.sample_rate,
        bit_depth: audio.bit_depth,
        bitrate: audio.bitrate,
        bpm,
        key: None, // key detection not yet implemented
        beat_grid,
        waveform,
        cue_points: Vec::new(),
        file_size,
        file_hash,
        year: audio.metadata.year,
        comment: None,
        track_number: audio.metadata.track_number,
        file_type: audio.file_type,
        quality,
    })
}

/// Only how high up the sound of the file at `path` reaches, for tuning and
/// checking that measure without the rest of the analysis.
pub fn quality_of_path(path: &Path) -> Result<bvault_core::Quality> {
    let file_size = std::fs::metadata(path)?.len();
    let hint_ext = path.extension().and_then(|e| e.to_str());
    let mut spectrum: Option<Spectrum> = None;
    let audio = decode::decode(
        Box::new(std::fs::File::open(path)?),
        hint_ext,
        |samples, rate| {
            spectrum
                .get_or_insert_with(|| Spectrum::new(rate))
                .push(samples)
        },
    )?;
    let spectrum = spectrum.ok_or(Error::NoDefaultTrack)?;
    let kbps = (file_size as f64 * 8.0 / audio.duration_secs.max(1.0) / 1000.0).round() as u32;
    Ok(spectrum.finish(&claims(&audio, kbps)))
}

fn claims(audio: &AudioInfo, kbps: u32) -> quality::Claims<'_> {
    quality::Claims {
        file_type: audio.file_type,
        kbps,
        sample_rate: audio.sample_rate,
        bits: audio.bit_depth,
        pcm: &audio.pcm,
    }
}

/// Convenience wrapper: open a path, hash it for identity, and analyze.
///
/// Handy for the CLI and tests. The worker uses [`analyze_source`] with a reader
/// the store hands it, so it never needs a filesystem path.
pub fn analyze_path(path: &Path, opts: &AnalyzeOptions) -> Result<TrackAnalysis> {
    let mut file_for_hash = std::fs::File::open(path)?;
    let mut hasher = bvault_hash::ContentHasher::new();
    std::io::copy(&mut file_for_hash, &mut hasher).map_err(|e| Error::Hash(e.to_string()))?;
    let file_hash = hasher.finalize();
    let file_size = std::fs::metadata(path)?.len();
    let hint_ext = path.extension().and_then(|e| e.to_str());
    let fallback_title = path.file_stem().and_then(|s| s.to_str());
    let file = std::fs::File::open(path)?;
    analyze_source(
        Box::new(file),
        hint_ext,
        file_size,
        file_hash,
        fallback_title,
        opts,
    )
}

/// Whether an extension (without the dot) is a supported audio format.
/// Handy for the store/ingestion to filter inputs before enqueueing analysis.
pub fn is_supported_extension(ext: &str) -> bool {
    matches!(
        ext.to_lowercase().as_str(),
        "mp3" | "flac" | "wav" | "aiff" | "aif" | "m4a" | "aac"
    )
}
