//! Is a downloaded file what it claims to be? Nobody checks what is shared on
//! Soulseek, and a "320" made from a 128 sounds bad only once it is loud.
//!
//! Lossy encoders throw away everything above some frequency, lower the fewer kbps
//! they have, and converting the result to a better format doesn't bring it back. The
//! cut is a cliff, which no instrument or studio makes by itself at 16 kHz.

use std::path::Path;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use bvault_jobs::SoulseekFile;

use crate::catalogue::is_lossless;

/// Bands the spectrum is summed up in.
const BAND_HZ: f32 = 250.0;
const WINDOW: usize = 4096;
/// One window in this many: the average doesn't need more.
const STRIDE: usize = 4;
/// Where a cut can tell something. Higher than this is how good files end too.
const CUTS_HZ: std::ops::Range<f32> = 10_000.0..20_500.0;

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Problem {
    #[error("bad_file: {0}")]
    Unreadable(String),
    #[error("bad_length: it lasts {actual} s, not {declared} s")]
    Length { declared: u32, actual: u32 },
    #[error("bad_quality: nothing above {cut_khz:.1} kHz")]
    Fake { cut_khz: f32 },
}

/// Decodes the whole file, as it will be when analyzed.
pub fn check(path: &Path, declared: &SoulseekFile) -> Result<(), Problem> {
    let unreadable = |e: &dyn std::fmt::Display| Problem::Unreadable(e.to_string());
    let file = std::fs::File::open(path).map_err(|e| unreadable(&e))?;
    let mut spectrum = None;
    let audio = bvault_analysis::decode(Box::new(file), Some(&declared.format), |samples, rate| {
        spectrum
            .get_or_insert_with(|| Spectrum::new(rate))
            .push(samples)
    })
    .map_err(|e| unreadable(&e))?;

    let actual = audio.duration_secs.round() as u32;
    if actual == 0 {
        return Err(Problem::Unreadable("it has no sound".into()));
    }
    if let Some(declared) = declared.duration_secs {
        if actual.abs_diff(declared) > 5 {
            return Err(Problem::Length { declared, actual });
        }
    }
    let cut = spectrum.and_then(|spectrum| spectrum.cut());
    match (cut, lowest_honest_cut(declared)) {
        (Some(cut), Some(lowest)) if cut < lowest => Err(Problem::Fake {
            cut_khz: cut / 1000.0,
        }),
        _ => Ok(()),
    }
}

/// The lowest cut of a file that is what it declares.
///
/// Measured with LAME on 16 songs: made from 128 kbps they end at 16.5 kHz, from 160 at
/// 17.5, from 192 at 18.75, and true 320s never below 19.75. Of 99 real 320s, 91 agree
/// and 8 are fakes. What can't be told: from 256 kbps, and from YouTube's Opus.
fn lowest_honest_cut(file: &SoulseekFile) -> Option<f32> {
    match file.kbps {
        _ if is_lossless(&file.format) => Some(19_000.0),
        Some(kbps) if kbps >= 310 => Some(19_000.0),
        Some(kbps) if kbps >= 250 => Some(18_000.0),
        Some(kbps) if kbps >= 190 => Some(15_500.0),
        _ => None,
    }
}

/// The average level of each band of a track.
struct Spectrum {
    rate: u32,
    fft: Arc<dyn Fft<f32>>,
    pending: Vec<f32>,
    skip: usize,
    bands: Vec<f64>,
    windows: u32,
}

impl Spectrum {
    fn new(rate: u32) -> Self {
        let bands = (rate as f32 / 2.0 / BAND_HZ) as usize;
        Self {
            rate,
            fft: FftPlanner::new().plan_fft_forward(WINDOW),
            pending: Vec::with_capacity(WINDOW),
            skip: 0,
            bands: vec![0.0; bands],
            windows: 0,
        }
    }

    fn push(&mut self, mut samples: &[f32]) {
        while !samples.is_empty() {
            if self.skip > 0 {
                let skipped = self.skip.min(samples.len());
                self.skip -= skipped;
                samples = &samples[skipped..];
                continue;
            }
            let taken = (WINDOW - self.pending.len()).min(samples.len());
            self.pending.extend_from_slice(&samples[..taken]);
            samples = &samples[taken..];
            if self.pending.len() == WINDOW {
                self.window();
                self.pending.clear();
                self.skip = WINDOW * (STRIDE - 1);
            }
        }
    }

    fn window(&mut self) {
        let mut bins: Vec<Complex<f32>> = self
            .pending
            .iter()
            .enumerate()
            .map(|(i, sample)| {
                let phase = i as f32 / WINDOW as f32 * std::f32::consts::TAU;
                Complex::new(sample * (0.5 - 0.5 * phase.cos()), 0.0)
            })
            .collect();
        self.fft.process(&mut bins);
        let bin_hz = self.rate as f32 / WINDOW as f32;
        for (i, bin) in bins[..WINDOW / 2].iter().enumerate() {
            let band = (i as f32 * bin_hz / BAND_HZ) as usize;
            if let Some(level) = self.bands.get_mut(band) {
                *level += f64::from(bin.norm_sqr());
            }
        }
        self.windows += 1;
    }

    /// In dB, from the lowest band up.
    fn levels(&self) -> Vec<f32> {
        let windows = f64::from(self.windows.max(1));
        self.bands
            .iter()
            .map(|sum| 10.0 * (sum / windows + 1e-12).log10() as f32)
            .collect()
    }

    /// The frequency from which there is suddenly nothing, if there is one.
    fn cut(&self) -> Option<f32> {
        find_cut(&self.levels())
    }
}

/// How much the level falls at a cliff, within [`EDGE`] bands.
const CLIFF_DB: f32 = 18.0;
const EDGE: usize = 3;

fn find_cut(levels: &[f32]) -> Option<f32> {
    let first = (CUTS_HZ.start / BAND_HZ) as usize;
    let last = ((CUTS_HZ.end / BAND_HZ) as usize).min(levels.len().checked_sub(EDGE + 2)?);
    let average = |range: &[f32]| range.iter().sum::<f32>() / range.len() as f32;
    (first..last)
        .map(|i| {
            let before = average(&levels[i - 3..i]);
            let after = &levels[i + EDGE - 1..];
            // Nothing comes back afterwards, unlike in a dip.
            let loudest_after = after.iter().copied().fold(f32::MIN, f32::max);
            (i, before - loudest_after)
        })
        .filter(|(_, fall)| *fall >= CLIFF_DB)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i as f32 * BAND_HZ)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::tests::file;

    const RATE: u32 = 44_100;

    /// Noise, which has every frequency, passed through the filter of an encoder that
    /// keeps up to `cut` Hz.
    fn noise_up_to(cut: f32, secs: usize) -> Vec<f32> {
        let mut seed = 1u32;
        let noise: Vec<f32> = (0..RATE as usize * secs)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as f32 / 65_536.0 - 0.5
            })
            .collect();
        let width = cut / RATE as f32;
        let filter: Vec<f32> = (-200..=200)
            .map(|i| {
                let x = i as f32 * std::f32::consts::PI;
                let ideal = if i == 0 {
                    2.0 * width
                } else {
                    (2.0 * width * x).sin() / x
                };
                ideal * (0.54 + 0.46 * (x / 200.0).cos())
            })
            .collect();
        noise
            .windows(filter.len())
            .map(|w| w.iter().zip(&filter).map(|(a, b)| a * b).sum())
            .collect()
    }

    fn wav(dir: &tempfile::TempDir, samples: &[f32]) -> std::path::PathBuf {
        let data: Vec<u8> = samples
            .iter()
            .flat_map(|s| ((s * 30_000.0) as i16).to_le_bytes())
            .collect();
        let mut bytes = Vec::new();
        bytes.extend(b"RIFF");
        bytes.extend((36 + data.len() as u32).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(RATE.to_le_bytes());
        bytes.extend((RATE * 2).to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(data);
        let path = dir.path().join("a.wav");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn a_converted_file_is_found_out_by_where_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let declared = file("a", r"x\a.wav", 0, 8);
        let converted = wav(&dir, &noise_up_to(16_000.0, 8));
        let problem = check(&converted, &declared).unwrap_err();
        assert!(matches!(problem, Problem::Fake { cut_khz } if (cut_khz - 16.0).abs() < 0.6));
        // The same sound is what one expects of fewer kbps.
        assert_eq!(lowest_honest_cut(&file("a", r"x\a.mp3", 128, 8)), None);

        let whole = wav(&dir, &noise_up_to(21_900.0, 8));
        assert_eq!(check(&whole, &declared), Ok(()));
    }

    #[test]
    fn a_dull_recording_is_not_a_fake() {
        // Falls little by little, as old records do, down to nothing.
        let levels: Vec<f32> = (0..88).map(|band| 40.0 - band as f32 * 1.5).collect();
        assert_eq!(find_cut(&levels), None);
        // A notch, with sound again above it.
        let mut notch = vec![30.0; 88];
        notch[60..64].fill(-40.0);
        assert_eq!(find_cut(&notch), None);
        let mut cliff = vec![30.0; 88];
        cliff[66..].fill(-40.0);
        let cut = find_cut(&cliff).unwrap();
        assert!((cut - 16_500.0).abs() <= 2.0 * BAND_HZ, "{cut}");
    }

    #[test]
    fn half_a_file_or_none_is_not_the_track() {
        let dir = tempfile::tempdir().unwrap();
        let path = wav(&dir, &noise_up_to(21_900.0, 8));
        let declared = file("a", r"x\a.wav", 0, 300);
        assert_eq!(
            check(&path, &declared),
            Err(Problem::Length {
                declared: 300,
                actual: 8
            })
        );
        std::fs::write(&path, b"<html>not here</html>").unwrap();
        assert!(matches!(
            check(&path, &declared),
            Err(Problem::Unreadable(_))
        ));
    }
}
