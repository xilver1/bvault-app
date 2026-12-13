//! Waveforms for Pioneer displays.
//!
//! The curves and constants reproduce what rekordbox draws. They were fitted to its
//! own analyses of 48 tracks, with the audio at hand: see §19 of the technical design.
//! Heights are absolute, so a quiet track looks quiet next to a loud one.

use bvault_core::{
    Waveform, WaveformColorEntry, WaveformColorPreview, WaveformColorPreviewColumn, WaveformColumn,
    WaveformDetail, WaveformPreview,
};

use crate::scan::Tick;

const PREVIEW_COLUMNS: usize = 400;
const COLOR_PREVIEW_COLUMNS: usize = 1200;
/// Two ticks for each 150th of a second.
const TICKS_PER_ENTRY: usize = 2;

pub fn draw(ticks: &[Tick]) -> Waveform {
    let mut entries: Vec<_> = ticks
        .chunks(TICKS_PER_ENTRY)
        .map(|group| detail_entry(&merge(group)))
        .collect();
    // Never without any, even for an empty track.
    if entries.is_empty() {
        entries.push(WaveformColorEntry::default());
    }
    Waveform {
        preview: WaveformPreview {
            columns: columns(ticks, PREVIEW_COLUMNS, preview_column),
        },
        color_preview: WaveformColorPreview {
            columns: columns(ticks, COLOR_PREVIEW_COLUMNS, color_preview_column),
        },
        detail: WaveformDetail { entries },
    }
}

/// `count` columns over the whole track. A track with fewer ticks repeats them.
fn columns<T>(ticks: &[Tick], count: usize, draw: impl Fn(&Tick) -> T) -> Vec<T> {
    let n = ticks.len();
    (0..count)
        .map(|i| {
            let from = i * n / count;
            let to = ((i + 1) * n / count).max(from + 1).min(n);
            draw(&merge(&ticks[from..to]))
        })
        .collect()
}

/// The highest peaks and the average power of a stretch.
fn merge(ticks: &[Tick]) -> Tick {
    let mut all = Tick::default();
    for tick in ticks {
        all.peak = all.peak.max(tick.peak);
        all.low = all.low.max(tick.low);
        all.mid = all.mid.max(tick.mid);
        all.high = all.high.max(tick.high);
        all.power += tick.power;
    }
    let count = ticks.len().max(1) as f32;
    all.power /= count;
    all
}

/// PWV5. The height is the power of the peak, and the colour says which band leads:
/// the strongest is full, the others in proportion.
fn detail_entry(tick: &Tick) -> WaveformColorEntry {
    let bands = [tick.low, tick.mid * 0.5, tick.high * 1.5];
    let strongest = bands.into_iter().fold(1e-6, f32::max);
    let [red, green, blue] = bands.map(|band| to_u8(band / strongest * 7.0, 7));
    WaveformColorEntry {
        red,
        green,
        blue,
        height: to_u8(tick.peak * tick.peak * 31.0, 31),
    }
}

/// PWAV, from the loudness and not from the peaks.
fn preview_column(tick: &Tick) -> WaveformColumn {
    // Loudness to height: flat at both ends, so it takes a table.
    const HEIGHTS: [(f32, f32); 9] = [
        (0.0, 1.0),
        (0.06, 2.2),
        (0.10, 4.2),
        (0.18, 9.7),
        (0.22, 13.8),
        (0.26, 17.5),
        (0.34, 21.5),
        (0.44, 24.0),
        (1.0, 27.0),
    ];
    let loudness = tick.power.sqrt();
    let height = HEIGHTS
        .windows(2)
        .find(|pair| loudness <= pair[1].0)
        .map_or(27.0, |pair| {
            let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
            y0 + (loudness - x0) / (x1 - x0) * (y1 - y0)
        });
    WaveformColumn {
        height: to_u8(height, 31),
        // Quiet parts are drawn lighter.
        whiteness: to_u8(5.0 - (height - 6.0).max(0.0) * 0.19, 5),
    }
}

/// PWV4. Two columns follow the lows, one the mids and one the highs.
fn color_preview_column(tick: &Tick) -> WaveformColorPreviewColumn {
    WaveformColorPreviewColumn {
        height: to_u8(tick.peak * 127.0, 127),
        luminance: to_u8(200.0 - tick.peak * 65.0, 255),
        blue: to_u8(tick.low.powf(0.8) * 122.0, 127),
        red: to_u8(tick.low * 122.0, 127),
        green: to_u8(tick.mid.powf(1.35) * 85.0, 127),
        blue2: to_u8(tick.high * 70.0, 127),
    }
}

fn to_u8(value: f32, max: u8) -> u8 {
    value.round().clamp(0.0, f32::from(max)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::tests::{scan, tone};

    const RATE: u32 = 44_100;

    fn drawn(samples: &[f32]) -> Waveform {
        draw(&scan(samples, RATE))
    }

    #[test]
    fn every_length_has_every_column() {
        for (secs, entries) in [(0.0, 1), (0.5, 75), (1.0, 150), (60.0, 9000)] {
            let waveform = drawn(&tone(secs, 440.0, 1.0, RATE));
            assert_eq!(waveform.preview.columns.len(), 400);
            assert_eq!(waveform.color_preview.columns.len(), 1200);
            assert_eq!(waveform.detail.entries.len(), entries);
        }
    }

    #[test]
    fn heights_are_those_of_rekordbox() {
        // As measured in its own files.
        for (level, detail, overview) in
            [(0.35, 4, 44), (0.55, 9, 70), (0.75, 17, 95), (1.0, 31, 127)]
        {
            let waveform = drawn(&tone(2.0, 600.0, level, RATE));
            assert_eq!(waveform.detail.entries[150].height, detail, "{level}");
            assert_eq!(waveform.color_preview.columns[600].height, overview);
        }
    }

    #[test]
    fn the_colour_tells_the_bands_apart() {
        let colour = |hz| {
            let e = drawn(&tone(2.0, hz, 0.5, RATE)).detail.entries[150];
            [e.red, e.green, e.blue]
        };
        assert!(matches!(colour(60.0), [7, 0..=1, 0]));
        assert!(matches!(colour(600.0), [0..=2, 7, 0..=2]));
        assert!(matches!(colour(6000.0), [0, 0..=1, 7]));
    }

    /// Nothing past 4:43 was looked at once, and then it was drawn in the wrong place.
    #[test]
    fn a_long_track_is_drawn_to_its_end() {
        let mut samples = tone(300.0, 60.0, 0.9, RATE); // bass
        samples.extend(tone(60.0, 60.0, 0.1, RATE)); // breakdown
        samples.extend(tone(240.0, 1000.0, 0.9, RATE)); // mids
        let waveform = drawn(&samples);
        assert_eq!(waveform.detail.entries.len(), 600 * 150);
        let at = |secs: usize| waveform.detail.entries[secs * 150];
        assert!(at(299).height > 20 && at(299).red == 7);
        assert!(at(330).height < 2);
        assert!(at(599).height > 20 && at(599).green == 7);
        let preview = |secs: usize| waveform.preview.columns[secs * 400 / 600].height;
        assert!(preview(290) > 20 && preview(330) < 5 && preview(590) > 20);
    }
}
