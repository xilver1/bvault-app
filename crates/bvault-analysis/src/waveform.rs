//! Waveform generation for Pioneer displays
//!
//! Generates both preview (PWAV) and detail (PWV5) waveforms using FFT
//! for frequency band separation (bass/mid/high → red/green/blue).

use std::ops::RangeInclusive;
use std::sync::Arc;

use bvault_core::{
    Waveform, WaveformColorEntry, WaveformColorPreview, WaveformColorPreviewColumn, WaveformColumn,
    WaveformDetail, WaveformPreview,
};
use rustfft::{num_complex::Complex, Fft, FftPlanner};

/// Average magnitude of the `fft_buffer` bins in `range` (inclusive).
/// Returns 0.0 for an empty range. This is the per-band energy used to map
/// bass/mid/high onto the red/green/blue channels of the color waveforms.
fn band_energy(fft_buffer: &[Complex<f32>], range: RangeInclusive<usize>) -> f32 {
    if range.is_empty() {
        return 0.0;
    }
    let count = (range.end() - range.start() + 1) as f32;
    fft_buffer[range].iter().map(|c| c.norm()).sum::<f32>() / count
}

const FFT_SIZE: usize = 1024;
/// PWV5 resolution, and the grain everything else is worked out from.
const ENTRIES_PER_SECOND: u32 = 150;
const PREVIEW_COLUMNS: usize = 400;
const COLOR_PREVIEW_COLUMNS: usize = 1200;

/// Spectrum of a stretch of audio, reduced to three bands.
struct Bands {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    bass: RangeInclusive<usize>,
    mid: RangeInclusive<usize>,
    high: RangeInclusive<usize>,
}

impl Bands {
    fn new(sample_rate: u32) -> Self {
        let bin_hz = sample_rate as f32 / FFT_SIZE as f32;
        let nyquist = FFT_SIZE / 2;
        let bass_start = (20.0 / bin_hz).ceil() as usize;
        let bass_end = (200.0 / bin_hz) as usize;
        let mid_end = (4000.0 / bin_hz) as usize;
        let high_end = ((20000.0 / bin_hz) as usize).min(nyquist);
        Self {
            fft: FftPlanner::new().plan_fft_forward(FFT_SIZE),
            // Hann
            window: (0..FFT_SIZE)
                .map(|i| {
                    0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / FFT_SIZE as f32).cos())
                })
                .collect(),
            bass: bass_start.max(1)..=bass_end.min(nyquist),
            mid: (bass_end + 1)..=mid_end.min(nyquist),
            high: (mid_end + 1)..=high_end,
        }
    }

    /// Bass, mid and high energy at the start of `samples`, silence after its end.
    fn energy(&self, samples: &[f32]) -> (f32, f32, f32) {
        let mut buffer: Vec<Complex<f32>> = (0..FFT_SIZE)
            .map(|i| Complex::new(samples.get(i).copied().unwrap_or(0.0) * self.window[i], 0.0))
            .collect();
        self.fft.process(&mut buffer);
        (
            band_energy(&buffer, self.bass.clone()),
            band_energy(&buffer, self.mid.clone()),
            band_energy(&buffer, self.high.clone()),
        )
    }
}

/// One 150th of a second, measured but not yet scaled: that takes the whole track.
#[derive(Clone, Copy)]
struct Entry {
    bass: f32,
    mid: f32,
    high: f32,
    rms: f32,
    peak: f32,
}

/// Builds the waveforms of a track from its samples as they are decoded, so that a
/// long one needs no more memory than a short one.
pub struct WaveformScan {
    bands: Bands,
    samples_per_entry: usize,
    /// Samples some entry still has to look at.
    pending: Vec<f32>,
    entries: Vec<Entry>,
}

impl WaveformScan {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            bands: Bands::new(sample_rate),
            samples_per_entry: (sample_rate / ENTRIES_PER_SECOND).max(1) as usize,
            pending: Vec::new(),
            entries: Vec::new(),
        }
    }

    /// The next mono samples of the track.
    pub fn push(&mut self, samples: &[f32]) {
        self.pending.extend_from_slice(samples);
        // An entry's spectrum looks past its own samples, into the following ones.
        let needed = self.samples_per_entry.max(FFT_SIZE);
        let mut start = 0;
        while self.pending.len() - start >= needed {
            self.measure(start);
            start += self.samples_per_entry;
        }
        self.pending.drain(..start);
    }

    fn measure(&mut self, start: usize) {
        let ahead = &self.pending[start..];
        let own = &ahead[..self.samples_per_entry.min(ahead.len())];
        let (bass, mid, high) = self.bands.energy(ahead);
        self.entries.push(Entry {
            bass,
            mid,
            high,
            rms: rms(own),
            peak: peak(own),
        });
    }

    /// `whole` is the complete track, when it was short enough to keep: the overviews
    /// are then computed from the samples themselves, as validated against the golden
    /// files. Otherwise they come from the entries, which cover the track to its end.
    pub fn finish(mut self, duration_secs: f64, whole: Option<&[f32]>) -> Waveform {
        let mut start = 0;
        while start < self.pending.len() {
            self.measure(start);
            start += self.samples_per_entry;
        }
        let count = (duration_secs * ENTRIES_PER_SECOND as f64).ceil() as usize;
        self.entries.truncate(count);

        let (preview, color_preview) = match whole {
            Some(samples) => (
                segments(samples, PREVIEW_COLUMNS)
                    .map(|s| s.map(|s| (rms(s), peak(s))).collect())
                    .unwrap_or_default(),
                segments(samples, COLOR_PREVIEW_COLUMNS)
                    .map(|s| {
                        s.map(|s| {
                            // The spectrum may run into the next segment.
                            let from = s.as_ptr() as usize - samples.as_ptr() as usize;
                            let ahead = &samples[from / std::mem::size_of::<f32>()..];
                            (self.bands.energy(ahead), rms(s))
                        })
                        .collect()
                    })
                    .unwrap_or_default(),
            ),
            None => (
                self.columns(PREVIEW_COLUMNS, |group| {
                    (
                        group_rms(group),
                        group.iter().map(|e| e.peak).fold(0.0, f32::max),
                    )
                }),
                self.columns(COLOR_PREVIEW_COLUMNS, |group| {
                    (
                        (group[0].bass, group[0].mid, group[0].high),
                        group_rms(group),
                    )
                }),
            ),
        };
        Waveform {
            preview: scale_preview(&preview),
            color_preview: scale_color_preview(&color_preview),
            detail: scale_detail(&self.entries, count.max(1)),
        }
    }

    /// The entries in `count` consecutive groups, each reduced to one value.
    fn columns<T>(&self, count: usize, reduce: impl Fn(&[Entry]) -> T) -> Vec<T> {
        let n = self.entries.len();
        if n < count {
            return Vec::new();
        }
        (0..count)
            .map(|i| reduce(&self.entries[i * n / count..(i + 1) * n / count]))
            .collect()
    }
}

/// `count` equal parts of `samples`, dropping a remainder shorter than one sample each.
/// None if there isn't at least a sample for each.
fn segments(samples: &[f32], count: usize) -> Option<impl Iterator<Item = &[f32]>> {
    let size = samples.len() / count;
    (size > 0).then(|| samples.chunks_exact(size).take(count))
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

fn group_rms(entries: &[Entry]) -> f32 {
    (entries.iter().map(|e| e.rms * e.rms).sum::<f32>() / entries.len() as f32).sqrt()
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max)
}

/// 95th percentile: the track's own loud-but-not-outlier level.
fn percentile_95(mut values: Vec<f32>) -> f32 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = ((values.len() as f32 * 0.95) as usize).min(values.len().saturating_sub(1));
    values.get(index).copied().unwrap_or(0.0).max(1e-6)
}

/// 400-column preview waveform (PWAV) from each column's RMS and peak; silent if empty.
fn scale_preview(levels: &[(f32, f32)]) -> WaveformPreview {
    // A fixed "* 4.0" boost saturates almost every column at height 31 on
    // loud material (any RMS > 0.25), which renders as a solid block.
    // Instead, normalize against the track's own loud-but-not-outlier level,
    // so a few loud transients don't crush the rest of the waveform.
    let reference = percentile_95(levels.iter().map(|l| l.0).collect());
    let mut columns: Vec<WaveformColumn> = levels
        .iter()
        .map(|&(rms, peak)| {
            // Golden PWAV never reaches 31: pooled max=25, p95~=22, and the
            // waveform sits mostly in the mid-20s with dips. Map the 95th
            // percentile to 22 so loud sections land there and only true peaks
            // approach the ceiling. (The old target of 28 still read as a block.)
            let height = ((rms / reference) * 22.0).clamp(0.0, 31.0) as u8;

            // Whiteness (crest factor). Golden caps at 5, so clamp there.
            let crest = if rms > 0.001 { peak / rms } else { 1.0 };
            let whiteness = ((crest - 1.0) / 2.0).clamp(0.0, 5.0) as u8;

            WaveformColumn { height, whiteness }
        })
        .collect();
    columns.resize(
        PREVIEW_COLUMNS,
        WaveformColumn {
            height: 0,
            whiteness: 0,
        },
    );
    WaveformPreview { columns }
}

/// 1200-column color preview (PWV4) from each column's band energies and RMS; silent if
/// empty.
fn scale_color_preview(levels: &[((f32, f32, f32), f32)]) -> WaveformColorPreview {
    let mut columns: Vec<WaveformColorPreviewColumn> = levels
        .iter()
        .map(|&((bass_energy, mid_energy, high_energy), rms)| {
            // Scale values for PWV4 format (7-bit values, 0-127)
            let boost = 16.0;
            let height = (rms * 127.0 * 4.0).clamp(0.0, 127.0) as u8;
            let luminance =
                ((bass_energy + mid_energy + high_energy) * boost).clamp(0.0, 127.0) as u8;
            let blue = (bass_energy * boost * 2.0).clamp(0.0, 127.0) as u8;
            let red = (bass_energy * boost).clamp(0.0, 127.0) as u8;
            let green = (mid_energy * boost * 1.5).clamp(0.0, 127.0) as u8;
            let blue2 = (high_energy * boost * 2.0).clamp(0.0, 127.0) as u8;

            WaveformColorPreviewColumn {
                height,
                luminance,
                blue,
                red,
                green,
                blue2,
            }
        })
        .collect();
    columns.resize(COLOR_PREVIEW_COLUMNS, WaveformColorPreviewColumn::default());
    WaveformColorPreview { columns }
}

/// Detail color waveform (PWV5), `count` entries long.
fn scale_detail(raw: &[Entry], count: usize) -> WaveformDetail {
    // Single shared reference (95th-percentile overall amplitude). Using a
    // SEPARATE reference per band would normalize each colour channel to the
    // same level and destroy the band balance - but golden PWV5 is strongly
    // red-forward on techno (r mean ~6.6, b ~3, g ~2). A shared reference
    // preserves that relative balance.
    let r_amp = percentile_95(raw.iter().map(|e| e.rms).collect());
    // Reference band energy: the loudest band's 95th percentile, so the
    // dominant band reaches ~7 and quieter bands scale proportionally.
    let r_band = percentile_95(raw.iter().map(|e| e.bass.max(e.mid).max(e.high)).collect());

    let mut entries = Vec::with_capacity(count);
    for entry in raw {
        let red = ((entry.bass / r_band) * 7.0).clamp(0.0, 7.0) as u8;
        let green = ((entry.mid / r_band) * 7.0).clamp(0.0, 7.0) as u8;
        let blue = ((entry.high / r_band) * 7.0).clamp(0.0, 7.0) as u8;

        // Golden PWV5 height: peaks reach 31 but the MEAN is low (~10),
        // i.e. quiet with occasional transients. Map p95 to ~18 so most
        // entries sit low and only transients approach the ceiling.
        let height = ((entry.rms / r_amp) * 18.0).clamp(0.0, 31.0) as u8;

        entries.push(WaveformColorEntry {
            red,
            green,
            blue,
            height,
        });
    }

    // Never more than one, where the duration rounds up. At the end, or everything
    // after it would play late.
    entries.resize(count, WaveformColorEntry::default());
    WaveformDetail { entries }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44100;

    fn scan(samples: &[f32], keep: bool) -> Waveform {
        let mut scan = WaveformScan::new(RATE);
        // In uneven pieces, as a decoder delivers them.
        for chunk in samples.chunks(1152) {
            scan.push(chunk);
        }
        scan.finish(samples.len() as f64 / RATE as f64, keep.then_some(samples))
    }

    fn tone(secs: f32, hz: f32, level: f32) -> Vec<f32> {
        (0..(secs * RATE as f32) as usize)
            .map(|i| level * (2.0 * std::f32::consts::PI * hz * i as f32 / RATE as f32).sin())
            .collect()
    }

    #[test]
    fn one_second() {
        let waveform = scan(&tone(1.0, 440.0, 1.0), true);
        assert_eq!(waveform.preview.columns.len(), 400);
        assert!(waveform.preview.columns.iter().all(|c| c.height > 0));
        assert_eq!(waveform.color_preview.columns.len(), 1200);
        // 1 second at 150 entries/sec
        assert_eq!(waveform.detail.entries.len(), 150);
    }

    #[test]
    fn nothing_at_all() {
        for keep in [true, false] {
            let waveform = scan(&[], keep);
            assert_eq!(waveform.preview.columns.len(), 400);
            assert_eq!(waveform.color_preview.columns.len(), 1200);
            assert_eq!(waveform.detail.entries.len(), 1);
        }
    }

    /// A track too long to keep used to lose everything after the first 283 seconds:
    /// the overviews showed only that part, stretched, and the detail started with as
    /// much silence as was missing at the end.
    #[test]
    fn a_long_track_is_drawn_to_its_end() {
        let mut samples = tone(4.0, 60.0, 0.5); // bass
        samples.extend(tone(2.0, 60.0, 0.05)); // breakdown
        samples.extend(tone(4.0, 1000.0, 0.5)); // mids
        let whole = scan(&samples, true);
        let long = scan(&samples, false);

        // The same detail, whether or not the samples were kept.
        let detail = |w: &Waveform| {
            w.detail
                .entries
                .iter()
                .map(|e| (e.red, e.green, e.blue, e.height))
                .collect::<Vec<_>>()
        };
        assert_eq!(detail(&long), detail(&whole));
        assert_eq!(long.detail.entries.len(), 1500);
        let at = |secs: f32| long.detail.entries[(secs * 150.0) as usize];
        assert!(at(0.5).height > 10 && at(0.5).red > at(0.5).green);
        assert!(at(5.0).height < 5);
        assert!(at(9.0).height > 10 && at(9.0).red < at(0.5).red);

        // And overviews that agree with the exact ones.
        for (a, b) in long.preview.columns.iter().zip(&whole.preview.columns) {
            assert!(a.height.abs_diff(b.height) <= 3, "{a:?} {b:?}");
        }
        let color = |w: &Waveform, column: usize| w.color_preview.columns[column];
        for column in [100, 600, 1100] {
            let (a, b) = (color(&long, column), color(&whole, column));
            assert!(a.height.abs_diff(b.height) <= 6, "{a:?} {b:?}");
            assert_eq!(a.green > a.red, b.green > b.red, "{a:?} {b:?}");
        }
    }
}
