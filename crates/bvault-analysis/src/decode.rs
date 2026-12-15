//! Audio decode: container/codec -> mono f32 PCM, plus the intrinsic audio
//! properties and embedded tag metadata rekordbox stores. Pure front-end — no
//! filesystem walking, no cache, no playlist knowledge.

use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, StandardTagKey};
use symphonia::core::probe::Hint;
use tracing::debug;

use bvault_core::{FileType, Mp3Header};

use crate::{Error, Result};

/// What the file itself tells, besides its sound.
pub struct AudioInfo {
    /// True decoded length in seconds.
    pub duration_secs: f64,
    pub sample_rate: u32,
    pub bit_depth: u16,
    pub bitrate: u32,
    pub file_type: FileType,
    pub metadata: Metadata,
    pub pcm: PcmStats,
}

/// What the samples themselves show, channel by channel, before they are mixed down.
#[derive(Debug, Default, Clone)]
pub struct PcmStats {
    /// Bits of the integer samples' container: 16, 24 or 32. None for floats.
    container_bits: Option<u32>,
    /// Every bit any integer sample ever had set.
    used: u32,
    /// Energy of the difference between left and right, and of both.
    side: f64,
    both: f64,
    /// Runs of three or more samples held flat at full scale.
    pub clipped: u32,
    run: [u32; 2],
    last: [f32; 2],
}

impl PcmStats {
    /// The bits the sound uses, when fewer than the file's `bits`: 16-bit sound
    /// padded with zeros to 24. Dither added on the way hides it.
    pub fn real_bits(&self, bits: u16) -> Option<u16> {
        let container = self.container_bits?;
        if self.used == 0 {
            return None;
        }
        let real = container.saturating_sub(self.used.trailing_zeros()) as u16;
        (real < bits).then_some(real)
    }

    /// Left and right the same: mono passed off as stereo.
    pub fn fake_stereo(&self) -> bool {
        self.both > 0.0 && self.side <= self.both * 1e-8
    }

    fn integer(&mut self, container: u32, sample: i32) {
        self.container_bits = Some(container);
        self.used |= sample as u32;
    }

    /// `frame` holds one sample a channel, scaled to ±1. Clipping is only looked for
    /// in integer samples: lossy decoders flatten whatever goes past full scale.
    fn frame(&mut self, frame: &[f32], integer: bool) {
        if let [left, right, ..] = frame {
            let (l, r) = (*left as f64, *right as f64);
            self.side += (l - r) * (l - r);
            self.both += l * l + r * r;
        }
        for ((run, last), x) in self.run.iter_mut().zip(&mut self.last).zip(frame) {
            // Held flat, not merely loud: decoders of lossy files go past full scale
            // where the wave itself was never cut.
            let flat = integer && x.abs() >= 0.9999 && (x - *last).abs() < 1e-6;
            *last = *x;
            if flat {
                *run += 1;
                if *run == 2 {
                    self.clipped += 1;
                }
            } else {
                *run = 0;
            }
        }
    }
}

/// Tag metadata read from the stream. Every field is optional: absence is the
/// caller's problem to resolve (fall back to an ingestion-supplied name), not
/// something the decoder invents.
#[derive(Debug, Default, Clone)]
pub struct Metadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub year: Option<u16>,
    pub track_number: Option<u32>,
}

/// Decode `source` to mono f32, all of which passes through `on_samples` (mono samples,
/// sample rate). None of it is kept: tracks can be hours long.
///
/// Times are those of rekordbox and the players, which hear the header frame of an MP3
/// made by LAME as a moment of silence. See [`Mp3Header`].
///
/// `hint_ext` is the extension without the dot; it helps Symphonia probe and
/// sets the `FileType` rekordbox records.
pub fn decode(
    mut source: Box<dyn MediaSource>,
    hint_ext: Option<&str>,
    mut on_samples: impl FnMut(&[f32], u32),
) -> Result<AudioInfo> {
    let header = match source.is_seekable() {
        true => Mp3Header::read(&mut *source)?,
        false => None,
    };
    let mss = MediaSourceStream::new(source, Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = hint_ext {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;
    let mut format = probed.format;

    // Pull track params out before the mutable borrows of decoding begin.
    let (codec_track_id, sample_rate, bit_depth, bitrate, codec_params) = {
        let track = format.default_track().ok_or(Error::NoDefaultTrack)?;
        let sample_rate = track
            .codec_params
            .sample_rate
            .ok_or(Error::UnknownSampleRate)?;
        let bit_depth = track.codec_params.bits_per_sample.unwrap_or(16) as u16;
        // kbps: from coded sample size when known, else estimate for lossless.
        let bitrate = track
            .codec_params
            .bits_per_coded_sample
            .map(|bps| (bps * sample_rate / 1000) as u32)
            .or_else(|| match bit_depth {
                16 => Some(sample_rate * 16 * 2 / 1000), // stereo 16-bit
                24 => Some(sample_rate * 24 * 2 / 1000), // stereo 24-bit
                _ => None,
            })
            .unwrap_or(320);
        (
            track.id,
            sample_rate,
            bit_depth,
            bitrate,
            track.codec_params.clone(),
        )
    };

    let mut decoder =
        symphonia::default::get_codecs().make(&codec_params, &DecoderOptions::default())?;

    let file_type = hint_ext.map(FileType::from_extension).unwrap_or_default();
    let metadata = read_metadata(&mut format);

    let mut chunk: Vec<f32> = Vec::new();
    let mut pcm = PcmStats::default();
    let mut total_samples = 0u64;
    let silence = header.map_or(0, |header| header.silence(sample_rate)) as usize;
    if silence > 0 {
        on_samples(&vec![0.0; silence], sample_rate);
        total_samples += silence as u64;
    }

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            // Clean end-of-stream: Symphonia surfaces it as an unexpected EOF.
            Err(symphonia::core::errors::Error::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(e) => return Err(e.into()),
        };
        if packet.track_id() != codec_track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // A damaged frame: players go on after a moment of silence.
            Err(symphonia::core::errors::Error::DecodeError(e)) => {
                debug!(error = e, "skipping a damaged packet");
                chunk.clear();
                chunk.resize(packet.dur() as usize, 0.0);
                total_samples += packet.dur();
                on_samples(&chunk, sample_rate);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        total_samples += decoded.frames() as u64;
        chunk.clear();
        append_mono_f32(&decoded, &mut chunk, &mut pcm);
        on_samples(&chunk, sample_rate);
    }

    let duration_secs = total_samples as f64 / sample_rate as f64;
    debug!(total_samples, duration_secs, "decoded audio");

    Ok(AudioInfo {
        duration_secs,
        sample_rate,
        bit_depth,
        bitrate,
        file_type,
        metadata,
        pcm,
    })
}

/// Read standard tags. Only the fields rekordbox needs are extracted.
fn read_metadata(format: &mut Box<dyn FormatReader>) -> Metadata {
    let mut m = Metadata::default();
    if let Some(rev) = format.metadata().current() {
        for tag in rev.tags() {
            match tag.std_key {
                Some(StandardTagKey::TrackTitle) => m.title = Some(tag.value.to_string()),
                Some(StandardTagKey::Artist) => m.artist = Some(tag.value.to_string()),
                Some(StandardTagKey::Album) => m.album = Some(tag.value.to_string()),
                Some(StandardTagKey::Genre) => m.genre = Some(tag.value.to_string()),
                Some(StandardTagKey::Date) => {
                    m.year = tag.value.to_string().get(..4).and_then(|s| s.parse().ok());
                }
                Some(StandardTagKey::TrackNumber) => {
                    m.track_number = tag.value.to_string().parse().ok();
                }
                _ => {}
            }
        }
    }
    m
}

/// Downmix a decoded buffer to mono f32 and append it, noting on the way what only
/// the separate channels and the integer samples show. Formats other than these
/// are skipped (rare for DJ libraries).
fn append_mono_f32(buffer: &AudioBufferRef, out: &mut Vec<f32>, pcm: &mut PcmStats) {
    fn mix<S: symphonia::core::sample::Sample>(
        buf: &symphonia::core::audio::AudioBuffer<S>,
        out: &mut Vec<f32>,
        pcm: &mut PcmStats,
        integer: bool,
        mut sample: impl FnMut(S, &mut PcmStats) -> f32,
    ) {
        let ch = buf.spec().channels.count();
        let mut frame = vec![0.0f32; ch];
        for i in 0..buf.frames() {
            for (c, slot) in frame.iter_mut().enumerate() {
                *slot = sample(buf.chan(c)[i], pcm);
            }
            pcm.frame(&frame, integer);
            out.push(frame.iter().sum::<f32>() / ch as f32);
        }
    }
    match buffer {
        AudioBufferRef::F32(buf) => mix(buf, out, pcm, false, |x, _| x),
        AudioBufferRef::S16(buf) => mix(buf, out, pcm, true, |x, pcm| {
            pcm.integer(16, x as i32);
            x as f32 / 32_768.0
        }),
        AudioBufferRef::S24(buf) => mix(buf, out, pcm, true, |x, pcm| {
            pcm.integer(24, x.inner());
            x.inner() as f32 / 8_388_608.0
        }),
        // FLAC's, shifted up to fill all 32 bits whatever the file's own.
        AudioBufferRef::S32(buf) => mix(buf, out, pcm, true, |x, pcm| {
            pcm.integer(32, x);
            x as f32 / 2_147_483_648.0
        }),
        _ => debug!("unsupported sample format, skipping packet"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixteen_bits_padded_to_twenty_four_show() {
        let mut padded = PcmStats::default();
        let mut real = PcmStats::default();
        for i in 0..1000i32 {
            let sixteen = (i * 37 % 65_536) - 32_768;
            padded.integer(24, sixteen << 8);
            real.integer(24, (sixteen << 8) | (i % 7));
        }
        assert_eq!(padded.real_bits(24), Some(16));
        assert_eq!(real.real_bits(24), None);
        // FLAC's, shifted up to 32 bits: a real 16-bit file uses all it says.
        let mut flac = PcmStats::default();
        for i in 1..1000i32 {
            flac.integer(32, (i * 37) << 16);
        }
        assert_eq!(flac.real_bits(16), None);
        assert_eq!(flac.real_bits(24), Some(16));
    }

    #[test]
    fn mono_passed_off_as_stereo_shows() {
        let (mut mono, mut stereo) = (PcmStats::default(), PcmStats::default());
        for i in 0..1000 {
            let x = (i as f32 * 0.1).sin() * 0.5;
            mono.frame(&[x, x], true);
            stereo.frame(&[x, x * 0.9], true);
        }
        assert!(mono.fake_stereo());
        assert!(!stereo.fake_stereo());
        assert!(!PcmStats::default().fake_stereo());
    }

    #[test]
    fn clipping_counts_runs_of_three_at_full_scale() {
        let mut pcm = PcmStats::default();
        for x in [
            0.5, 1.0, 1.0, 1.0, 1.0, 0.2, 1.0, 1.0, 0.1, -1.0, -1.0, -1.0,
        ] {
            pcm.frame(&[x, 0.0], true);
        }
        assert_eq!(pcm.clipped, 2);
        // A lossy decoder going past full scale is not a flat cut.
        let mut lossy = PcmStats::default();
        for x in [1.02f32, 1.05, 1.01, 1.03, 0.98] {
            lossy.frame(&[x.min(1.0), 0.0], false);
        }
        assert_eq!(lossy.clipped, 0);
    }
}
