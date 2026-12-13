//! Audio decode: container/codec -> mono f32 PCM, plus the intrinsic audio
//! properties and embedded tag metadata rekordbox stores. Pure front-end — no
//! filesystem walking, no cache, no playlist knowledge.

use std::io::{Read, Seek, SeekFrom};

use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, StandardTagKey};
use symphonia::core::probe::Hint;
use tracing::debug;

use bvault_core::FileType;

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
/// made by LAME as a moment of silence. See [`has_lame_header`].
///
/// `hint_ext` is the extension without the dot; it helps Symphonia probe and
/// sets the `FileType` rekordbox records.
pub fn decode(
    mut source: Box<dyn MediaSource>,
    hint_ext: Option<&str>,
    mut on_samples: impl FnMut(&[f32], u32),
) -> Result<AudioInfo> {
    let leading_silence = has_lame_header(&mut source)?;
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
    let mut total_samples = 0u64;
    if leading_silence {
        // One frame, of which the older, slower formats have half.
        let frame = if sample_rate >= 32_000 { 1152 } else { 576 };
        on_samples(&vec![0.0; frame], sample_rate);
        total_samples += frame as u64;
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
        append_mono_f32(&decoded, &mut chunk);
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
    })
}

/// Is it an MP3 whose first frame carries no sound but a header signed by LAME?
///
/// Decoders skip that frame, and so do rekordbox and the players unless LAME signed it:
/// then everything is 26 ms later for them. FFmpeg signs as `Lavc`, and some as `Lame`,
/// which don't count. Found by comparing with rekordbox's analyses: 48 tracks of 48.
fn has_lame_header(source: &mut Box<dyn MediaSource>) -> Result<bool> {
    if !source.is_seekable() {
        return Ok(false);
    }
    let start = source.stream_position()?;
    let mut head = [0u8; 10];
    let mut frame = Vec::new();
    if source.read(&mut head)? == head.len() {
        let tag = match &head {
            // ID3v2, whose size has seven bits in each byte.
            [b'I', b'D', b'3', _, _, _, size @ ..] => {
                10 + size.iter().fold(0, |n, b| n << 7 | u64::from(b & 0x7F))
            }
            _ => 0,
        };
        source.seek(SeekFrom::Start(start + tag))?;
        // The header comes right after the frame's side information.
        source.by_ref().take(200).read_to_end(&mut frame)?;
    }
    source.seek(SeekFrom::Start(start))?;
    let is_mp3 = matches!(frame[..], [0xFF, second, ..] if second & 0xE6 == 0xE2);
    Ok(is_mp3 && signature(&frame) == Some(b"LAME"))
}

/// Who signed the `Xing` or `Info` header of an MP3 frame.
fn signature(frame: &[u8]) -> Option<&[u8]> {
    let at = frame
        .windows(4)
        .position(|w| w == b"Xing" || w == b"Info")?;
    let flags = *frame.get(at + 7)?;
    // Optional fields: frames, bytes, table of contents, quality.
    let fields: usize = [4, 4, 100, 4]
        .iter()
        .enumerate()
        .filter(|(bit, _)| flags & 1 << bit != 0)
        .map(|(_, size)| size)
        .sum();
    frame.get(at + 8 + fields..)?.get(..4)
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

/// Downmix a decoded buffer to mono f32 and append it. Formats other than the
/// three common PCM widths are skipped (rare for DJ libraries).
fn append_mono_f32(buffer: &AudioBufferRef, out: &mut Vec<f32>) {
    match buffer {
        AudioBufferRef::F32(buf) => {
            let ch = buf.spec().channels.count();
            for frame in 0..buf.frames() {
                let sum: f32 = (0..ch).map(|c| buf.chan(c)[frame]).sum();
                out.push(sum / ch as f32);
            }
        }
        AudioBufferRef::S16(buf) => {
            let ch = buf.spec().channels.count();
            for frame in 0..buf.frames() {
                let sum: f32 = (0..ch).map(|c| buf.chan(c)[frame] as f32 / 32768.0).sum();
                out.push(sum / ch as f32);
            }
        }
        AudioBufferRef::S32(buf) => {
            let ch = buf.spec().channels.count();
            for frame in 0..buf.frames() {
                let sum: f32 = (0..ch)
                    .map(|c| buf.chan(c)[frame] as f32 / 2_147_483_648.0)
                    .sum();
                out.push(sum / ch as f32);
            }
        }
        _ => debug!("unsupported sample format, skipping packet"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The start of an MP3: ID3 tag, frame header, side information, Info header.
    fn mp3(tag: usize, signed: &[u8]) -> Box<dyn MediaSource> {
        let mut file = Vec::new();
        if tag > 0 {
            file.extend(b"ID3\x04\0\0");
            file.extend([0, 0, (tag >> 7) as u8, (tag & 0x7F) as u8]);
            file.resize(10 + tag, 0);
        }
        file.extend([0xFF, 0xFB, 0x90, 0x64]);
        file.extend([0; 32]);
        file.extend(b"Info\0\0\0\x0F");
        file.extend([0; 112]);
        file.extend(signed);
        file.extend([0; 400]);
        Box::new(Cursor::new(file))
    }

    #[test]
    fn only_the_header_of_lame_takes_time() {
        for tag in [0, 45, 1000] {
            for (signed, expected) in [
                (b"LAME3.100", true),
                (b"Lavc61.19", false),
                (b"Lame3.100", false),
            ] {
                let mut source = mp3(tag, signed);
                assert_eq!(has_lame_header(&mut source).unwrap(), expected);
                assert_eq!(source.stream_position().unwrap(), 0);
            }
        }
        for other in [&b""[..], b"fLaC", b"RIFF....WAVEfmt LAME"] {
            let mut source: Box<dyn MediaSource> = Box::new(Cursor::new(other.to_vec()));
            assert!(!has_lame_header(&mut source).unwrap());
        }
    }
}
