//! Whether a track is as good as its file says: how high up its sound reaches.
//!
//! Lossy encoders cut the treble at a height that depends on the bitrate: LAME at
//! 128 kbps stops at 17 kHz, at 320 kbps at 20.5 kHz, and a lossless file goes on
//! to where the recording ends, near 22 kHz. Re-encoding at a higher bitrate brings
//! nothing back, so a 320 kbps file made from a 128 kbps one still stops at 17 kHz.
//! That cut is a cliff in the spectrum, far steeper than music ever falls off by
//! itself, and it is what a spectrogram such as Spek shows.
//!
//! The spectrum is averaged over the whole track, from the same mono samples as the
//! rest of the analysis, and the highest cliff is looked for in it.

use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use bvault_core::{FileType, Quality, Sound};

use crate::decode::PcmStats;

/// About 93 ms at 44.1 kHz, 10.8 Hz per bin.
const SIZE: usize = 4096;
/// Quieter blocks say nothing of the treble: fade-ins, breaks, silence.
const LOUD_ENOUGH: f32 = 0.01;
/// Fewer loud blocks than this, about 10 s, and there is no telling.
const ENOUGH_BLOCKS: u32 = 100;
/// Width of the bands the spectrum is looked at in.
const BAND_HZ: f64 = 100.0;
/// The bands a cliff must stand on: all of them as loud as this before it.
const BEFORE: usize = 3;
/// Room left for the encoder's filter to fall, between the cliff and what it leaves.
const FALL: usize = 5;
/// How much lower everything above the cliff must be. Music fades by a few dB per
/// kHz, encoders' filters by more than this within a few hundred Hz. Not much more,
/// though: what they leave above is not silence but a flat floor of their own, which
/// in a bright track is only 15 dB below the music.
const CLIFF_DB: f64 = 12.0;
/// No encoder cuts lower than this at a bitrate anyone shares music at; below it, a
/// fall is the shape of the music.
const LOWEST_CUT_HZ: f64 = 10_000.0;
/// With no cliff, the treble must be at least this loud to say there is none: in a
/// dark track it sinks into the recording's own noise, and so would a cut.
const TREBLE_DB: f64 = -85.0;
const TREBLE_HZ: (f64, f64) = (19_000.0, 20_500.0);
/// A cliff stands on music, not on the noise far below it, where a resampler's
/// stray tone makes cliffs of its own.
const MUSIC_DB: f64 = -105.0;
/// Above what a 48 kHz file can hold, in a file of more: "nothing" is this far below
/// the treble of the music.
const NOTHING_DB: f64 = 40.0;
/// Opus ends every frame at 20 kHz, whatever its bitrate; LAME's 320 kbps reaches
/// 20.4 at 48 kHz. Treble this much weaker just above 20 than just below is Opus.
const OPUS_DROP_DB: f64 = 15.0;
/// Bands next to the Nyquist frequency, where resamplers leave their own edge.
const EDGE_HZ: f64 = 300.0;
/// What reaches this high is all a 44.1 kHz recording can hold.
const FULL_HZ: u32 = 21_000;

pub(crate) struct Spectrum {
    sample_rate: u32,
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    pending: Vec<f32>,
    block: Vec<Complex<f32>>,
    power: Vec<f64>,
    blocks: u32,
}

impl Spectrum {
    pub(crate) fn new(sample_rate: u32) -> Self {
        let window = (0..SIZE)
            .map(|i| {
                let x = std::f32::consts::PI * 2.0 * i as f32 / SIZE as f32;
                0.5 - 0.5 * x.cos()
            })
            .collect();
        Self {
            sample_rate,
            fft: FftPlanner::new().plan_fft_forward(SIZE),
            window,
            pending: Vec::with_capacity(SIZE * 2),
            block: vec![Complex::default(); SIZE],
            power: vec![0.0; SIZE / 2 + 1],
            blocks: 0,
        }
    }

    pub(crate) fn push(&mut self, samples: &[f32]) {
        self.pending.extend_from_slice(samples);
        let mut start = 0;
        while self.pending.len() - start >= SIZE {
            self.add(start);
            start += SIZE;
        }
        self.pending.drain(..start);
    }

    fn add(&mut self, start: usize) {
        let samples = &self.pending[start..start + SIZE];
        let rms = (samples.iter().map(|x| x * x).sum::<f32>() / SIZE as f32).sqrt();
        if rms < LOUD_ENOUGH {
            return;
        }
        for ((slot, x), w) in self.block.iter_mut().zip(samples).zip(&self.window) {
            *slot = Complex::new(x * w, 0.0);
        }
        self.fft.process(&mut self.block);
        for (power, bin) in self.power.iter_mut().zip(&self.block) {
            *power += bin.norm_sqr() as f64;
        }
        self.blocks += 1;
    }

    /// The bands' levels in dB, the loudest at 0, and each band's width in Hz.
    fn bands(&self) -> (Vec<f64>, f64) {
        let bin_hz = self.sample_rate as f64 / SIZE as f64;
        let per_band = (BAND_HZ / bin_hz).round().max(1.0) as usize;
        let usable = ((self.sample_rate as f64 / 2.0 - EDGE_HZ) / bin_hz) as usize;
        let levels: Vec<f64> = self.power[1..usable.min(self.power.len())]
            .chunks_exact(per_band)
            .map(|bins| 10.0 * (bins.iter().sum::<f64>() / bins.len() as f64 + 1e-30).log10())
            .collect();
        let top = levels.iter().cloned().fold(f64::MIN, f64::max);
        (
            levels.into_iter().map(|db| db - top).collect(),
            per_band as f64 * bin_hz,
        )
    }

    /// Where the sound stops, if it stops short.
    fn cutoff_hz(&self) -> Option<u32> {
        let (db, band_hz) = self.bands();
        let highest_above = {
            // highest_above[b] = the loudest of bands b.. up to the top.
            let mut max = vec![f64::MIN; db.len() + 1];
            for b in (0..db.len()).rev() {
                max[b] = max[b + 1].max(db[b]);
            }
            max
        };
        let lowest = ((LOWEST_CUT_HZ / band_hz) as usize).max(BEFORE);
        (lowest..db.len().saturating_sub(FALL))
            .rev()
            .find(|&b| {
                let standing = db[b - BEFORE..b].iter().cloned().fold(f64::MAX, f64::min);
                standing >= MUSIC_DB && standing - highest_above[b + FALL] >= CLIFF_DB
            })
            .map(|b| (b as f64 * band_hz + band_hz / 2.0).round() as u32)
    }

    /// The level of the highest treble a 320 kbps MP3 keeps, as power.
    fn treble_db(&self) -> f64 {
        self.level_db(TREBLE_HZ.0, TREBLE_HZ.1)
    }

    /// For a file of more than 48 kHz, the rate its sound was made at when nothing
    /// is above what that rate holds: 44.1 or 48 kHz passed off as more. A native
    /// recording filtered as low looks the same; the card says what is seen.
    fn made_at(&self) -> Option<u32> {
        let (db, band_hz) = self.bands();
        let music = self.level_db(12_000.0, 20_000.0);
        let above = db[((24_500.0 / band_hz) as usize).min(db.len())..]
            .iter()
            .cloned()
            .fold(f64::MIN, f64::max);
        (above < music - NOTHING_DB).then(|| {
            // What only a 48 kHz recording has: sound just under its 24 kHz.
            match self.level_db(22_800.0, 23_800.0) > music - 30.0 {
                true => 48_000,
                false => 44_100,
            }
        })
    }

    /// Opus's wall at 20 kHz: treble up to it, and much less just above.
    fn opus_edge(&self) -> bool {
        let below = self.level_db(19_500.0, 19_900.0);
        below > TREBLE_DB && below - self.level_db(20_150.0, 20_350.0) >= OPUS_DROP_DB
    }

    /// The average level between two heights, as power.
    fn level_db(&self, from_hz: f64, to_hz: f64) -> f64 {
        let (db, band_hz) = self.bands();
        let (from, to) = (
            (from_hz / band_hz) as usize,
            ((to_hz / band_hz) as usize).min(db.len()),
        );
        if from >= to {
            return f64::MIN;
        }
        let power = db[from..to]
            .iter()
            .map(|db| 10f64.powf(db / 10.0))
            .sum::<f64>();
        10.0 * (power / (to - from) as f64).log10()
    }
}

/// What the file says, what its samples show and how it was cut: all a quality
/// judgment needs besides the spectrum.
pub(crate) struct Claims<'a> {
    pub file_type: FileType,
    /// Its average bitrate, from its size and length.
    pub kbps: u32,
    pub sample_rate: u32,
    pub bits: u16,
    pub pcm: &'a PcmStats,
}

impl Spectrum {
    pub(crate) fn finish(&self, claims: &Claims) -> Quality {
        let says = claimed(claims);
        let mut quality = Quality {
            sounds_like: Sound::Unknown,
            claims: says.clone(),
            cutoff_hz: None,
            sample_rate: claims.sample_rate,
            real_sample_rate: None,
            bits: (says == Sound::Lossless).then_some(claims.bits),
            real_bits: match says {
                Sound::Lossless => claims.pcm.real_bits(claims.bits),
                _ => None,
            },
            fake_stereo: claims.pcm.fake_stereo(),
            clipped: claims.pcm.clipped,
            reaches_320: None,
        };
        if self.blocks < ENOUGH_BLOCKS {
            return quality;
        }
        let cutoff = self.cutoff_hz();
        quality.cutoff_hz = cutoff;
        // Made at 44.1 or 48 kHz and passed off as more: nothing above their limit.
        if claims.sample_rate > 48_000 {
            quality.real_sample_rate = self.made_at();
        }
        let heard = match cutoff.and_then(sounds_like_kbps) {
            // Only at 48 kHz, Opus's own rate: at 44.1 LAME's 320 cuts there too.
            _ if claims.sample_rate == 48_000 && self.opus_edge() => {
                quality.cutoff_hz = Some(20_000);
                Sound::Opus
            }
            Some(kbps) => Sound::Lossy {
                codec: "mp3".into(),
                kbps,
            },
            // Cut nowhere, or only where the recording ends, but nothing up there to
            // show it: a cut would sink in the noise as well.
            None if cutoff.is_none() && self.treble_db() < TREBLE_DB => return quality,
            None => Sound::Lossless,
        };
        // Never better than the file says: a real 192 kbps MP3 is a 192. Nor a step
        // worse: encoders and VBR averages differ by that much without any loss.
        quality.sounds_like = if worth(&heard) < worth(&says) && !one_step_apart(&heard, &says) {
            heard
        } else {
            says
        };
        quality.reaches_320 = Some(worth(&quality.sounds_like) >= 320);
        quality
    }
}

/// The usual MP3 bitrates, from the least.
const RATES: [u32; 9] = [64, 96, 112, 128, 160, 192, 224, 256, 320];

/// Two MP3 bitrates next to each other in [`RATES`].
fn one_step_apart(a: &Sound, b: &Sound) -> bool {
    let step = |sound: &Sound| match sound {
        Sound::Lossy { codec, kbps } if codec == "mp3" => RATES.iter().position(|r| r == kbps),
        _ => None,
    };
    matches!((step(a), step(b)), (Some(a), Some(b)) if a.abs_diff(b) <= 1)
}

/// What the file says it is.
fn claimed(claims: &Claims) -> Sound {
    let codec = match claims.file_type {
        FileType::Flac | FileType::Wav | FileType::Aiff => return Sound::Lossless,
        FileType::Mp3 => "mp3",
        FileType::M4a => "aac",
        FileType::Unknown => "lossy",
    };
    // Cover art counts in the size, so the nearest of the usual rates, not above.
    let kbps = RATES
        .into_iter()
        .min_by_key(|rate| rate.abs_diff(claims.kbps))
        .unwrap_or(320);
    Sound::Lossy {
        codec: codec.into(),
        kbps,
    }
}

/// How a sound compares with an MP3 of that many kbps: AAC and the newer codecs
/// match MP3 with about a fifth less (AAC 256 is sold as the equal of MP3 320).
fn worth(sound: &Sound) -> u32 {
    match sound {
        Sound::Lossless => u32::MAX,
        Sound::Lossy { codec, kbps } if codec == "mp3" => *kbps,
        Sound::Lossy { kbps, .. } => kbps * 5 / 4,
        // Two lossy steps: below 320, though how far can't be told.
        Sound::Opus => 256,
        Sound::Unknown => 0,
    }
}

/// The bitrate an MP3 cut at that height was made at, measured on LAME's own
/// encodes; `None` from where only lossless files and the best encoders reach.
fn sounds_like_kbps(cutoff_hz: u32) -> Option<u32> {
    match cutoff_hz {
        0..=11_999 => Some(64),
        12_000..=14_999 => Some(96),
        15_000..=16_499 => Some(112),
        16_500..=17_299 => Some(128),
        17_300..=18_099 => Some(160),
        18_100..=19_099 => Some(192),
        19_100..=19_899 => Some(256),
        19_900..=FULL_HZ => Some(320),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44_100;

    /// Noise whose level at each height `level_db` gives, nothing where it gives
    /// `None`. Made a block at a time and periodic within it, so that each block the
    /// measure looks at holds exactly that spectrum.
    fn noise(seconds: f64, level_db: impl Fn(f64) -> Option<f64>) -> Vec<f32> {
        noise_at(seconds, level_db, RATE)
    }

    fn noise_at(seconds: f64, level_db: impl Fn(f64) -> Option<f64>, rate: u32) -> Vec<f32> {
        let inverse = FftPlanner::<f32>::new().plan_fft_inverse(SIZE);
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f32 / (1u64 << 53) as f32
        };
        let blocks = (seconds * rate as f64 / SIZE as f64) as usize;
        let mut out = Vec::with_capacity(blocks * SIZE);
        for _ in 0..blocks {
            let mut bins = vec![Complex::default(); SIZE];
            for k in 1..SIZE / 2 {
                let hz = k as f64 * rate as f64 / SIZE as f64;
                if let Some(db) = level_db(hz) {
                    let bin = Complex::from_polar(
                        10f32.powf(db as f32 / 20.0),
                        random() * std::f32::consts::TAU,
                    );
                    bins[k] = bin;
                    bins[SIZE - k] = bin.conj();
                }
            }
            inverse.process(&mut bins);
            out.extend(bins.iter().map(|bin| bin.re * 0.002));
        }
        out
    }

    fn measure(samples: &[f32], file_type: FileType, kbps: u32) -> Quality {
        measure_at(samples, file_type, kbps, RATE)
    }

    fn measure_at(samples: &[f32], file_type: FileType, kbps: u32, rate: u32) -> Quality {
        let mut spectrum = Spectrum::new(rate);
        // In pieces of an odd size, as packets come.
        for piece in samples.chunks(1152) {
            spectrum.push(piece);
        }
        spectrum.finish(&Claims {
            file_type,
            kbps,
            sample_rate: rate,
            bits: 16,
            pcm: &PcmStats::default(),
        })
    }

    fn mp3(kbps: u32) -> Sound {
        Sound::Lossy {
            codec: "mp3".into(),
            kbps,
        }
    }

    /// Music-like: a little quieter the higher up, and nothing above `cut`.
    fn cut_at(cut: f64) -> impl Fn(f64) -> Option<f64> {
        move |hz| (hz < cut).then(|| -hz / 1000.0)
    }

    #[test]
    fn a_full_track_is_what_it_says() {
        let full = noise(20.0, cut_at(f64::MAX));
        let flac = measure(&full, FileType::Flac, 900);
        assert_eq!(
            (flac.sounds_like, flac.claims),
            (Sound::Lossless, Sound::Lossless)
        );
        assert_eq!(flac.reaches_320, Some(true));
        let lame = measure(&full, FileType::Mp3, 317);
        assert_eq!((lame.sounds_like, lame.claims), (mp3(320), mp3(320)));
    }

    #[test]
    fn a_320_made_from_a_128_sounds_like_a_128() {
        let quality = measure(&noise(20.0, cut_at(16_900.0)), FileType::Mp3, 320);
        assert_eq!((quality.sounds_like, quality.claims), (mp3(128), mp3(320)));
        assert_eq!(quality.reaches_320, Some(false));
        let cutoff = quality.cutoff_hz.unwrap();
        // To a band of 100 Hz.
        assert!((16_800..=17_100).contains(&cutoff), "{cutoff}");
    }

    #[test]
    fn never_better_than_the_file_says() {
        // A real 192: its cut is a 192's, but a full spectrum would not make it more.
        let cut = measure(&noise(20.0, cut_at(18_600.0)), FileType::Mp3, 192);
        assert_eq!(cut.sounds_like, mp3(192));
        let full = measure(&noise(20.0, cut_at(f64::MAX)), FileType::Mp3, 190);
        assert_eq!(full.sounds_like, mp3(192));
        assert_eq!(full.reaches_320, Some(false));
    }

    #[test]
    fn a_step_apart_is_no_loss() {
        // LAME's VBR averages 224 kbps on dense music and cuts where its 192 does.
        let vbr = measure(&noise(20.0, cut_at(18_900.0)), FileType::Mp3, 226);
        assert_eq!(vbr.sounds_like, mp3(224));
        let two_steps = measure(&noise(20.0, cut_at(16_900.0)), FileType::Mp3, 226);
        assert_eq!(two_steps.sounds_like, mp3(128));
    }

    #[test]
    fn aac_256_reaches_320() {
        let quality = measure(&noise(20.0, cut_at(f64::MAX)), FileType::M4a, 256);
        let aac = Sound::Lossy {
            codec: "aac".into(),
            kbps: 256,
        };
        assert_eq!(quality.sounds_like, aac);
        assert_eq!(quality.reaches_320, Some(true));
    }

    #[test]
    fn a_real_320_stops_where_lame_stops_it() {
        let quality = measure(&noise(20.0, cut_at(20_500.0)), FileType::Mp3, 320);
        assert_eq!(quality.sounds_like, mp3(320));
        assert_eq!(quality.reaches_320, Some(true));
    }

    #[test]
    fn a_lossless_file_made_from_an_mp3_sounds_like_the_mp3() {
        let from_320 = measure(&noise(20.0, cut_at(20_500.0)), FileType::Flac, 1000);
        assert_eq!(
            (from_320.sounds_like, from_320.claims),
            (mp3(320), Sound::Lossless)
        );
        let from_128 = measure(&noise(20.0, cut_at(16_900.0)), FileType::Wav, 1411);
        assert_eq!(from_128.sounds_like, mp3(128));
    }

    #[test]
    fn opus_converted_to_320_sounds_worse() {
        // Opus's wall at 20 kHz, then LAME's own lowpass at 20.5 over what is left.
        let opus = |hz: f64| match hz {
            hz if hz < 20_000.0 => Some(-hz / 1000.0),
            hz if hz < 20_500.0 => Some(-55.0),
            _ => None,
        };
        let converted = measure_at(&noise_at(20.0, opus, 48_000), FileType::Mp3, 320, 48_000);
        assert_eq!(converted.sounds_like, Sound::Opus);
        assert_eq!(converted.reaches_320, Some(false));
        assert_eq!(converted.cutoff_hz, Some(20_000));
        // A real 320 at 48 kHz keeps its treble up to 20.4.
        let real = measure_at(
            &noise_at(20.0, cut_at(20_450.0), 48_000),
            FileType::Mp3,
            320,
            48_000,
        );
        assert_eq!(real.sounds_like, mp3(320));
        // At 44.1 kHz LAME's 320 cuts at 20 as well: no telling.
        let cd = measure(&noise(20.0, opus), FileType::Mp3, 320);
        assert_eq!(cd.sounds_like, mp3(320));
    }

    #[test]
    fn a_96_khz_file_made_from_a_cd_says_so() {
        let rate = 96_000;
        let inverse = FftPlanner::<f32>::new().plan_fft_inverse(SIZE);
        let mut samples = Vec::new();
        for block in 0..500 {
            // Nothing above 22 kHz, as a CD upsampled.
            let mut bins = vec![Complex::default(); SIZE];
            for k in 1..SIZE / 2 {
                let hz = k as f64 * rate as f64 / SIZE as f64;
                if hz < 21_800.0 {
                    let bin = Complex::from_polar(1.0, (k * 7 + block) as f32);
                    bins[k] = bin;
                    bins[SIZE - k] = bin.conj();
                }
            }
            inverse.process(&mut bins);
            samples.extend(bins.iter().map(|bin| bin.re * 0.002));
        }
        let quality = measure_at(&samples, FileType::Flac, 4000, rate);
        assert_eq!(quality.real_sample_rate, Some(44_100));
        assert_eq!(quality.sounds_like, Sound::Lossless);
    }

    #[test]
    fn what_an_encoder_leaves_above_its_cut_does_not_hide_it() {
        // A flat floor 15 dB below the music, as LAME leaves in a bright track.
        let floor = noise(20.0, |hz| {
            Some(if hz < 16_900.0 { -hz / 1000.0 } else { -32.0 })
        });
        let quality = measure(&floor, FileType::Mp3, 320);
        assert_eq!(quality.sounds_like, mp3(128));
    }

    #[test]
    fn music_that_fades_by_itself_has_no_cut() {
        // Steeply for music, 6 dB a kHz above 10 kHz, but no cliff.
        let fading = noise(20.0, |hz| Some(-(hz - 10_000.0).max(0.0) * 0.006));
        let quality = measure(&fading, FileType::Mp3, 320);
        assert_eq!(quality.sounds_like, mp3(320));
        assert_eq!(quality.cutoff_hz, None);
    }

    #[test]
    fn with_too_little_to_go_on_there_is_no_telling() {
        let short = measure(&noise(5.0, cut_at(16_900.0)), FileType::Mp3, 320);
        assert_eq!(
            (short.sounds_like, short.reaches_320),
            (Sound::Unknown, None)
        );
        assert_eq!(short.claims, mp3(320));
        let silent = measure(&vec![0.0; RATE as usize * 30], FileType::Mp3, 320);
        assert_eq!(silent.sounds_like, Sound::Unknown);
        // All bass: whatever was cut above, there was nothing there to cut.
        let dark = measure(
            &noise(20.0, |hz| (hz < 4_000.0).then_some(0.0)),
            FileType::Mp3,
            320,
        );
        assert_eq!(dark.sounds_like, Sound::Unknown);
    }
}
