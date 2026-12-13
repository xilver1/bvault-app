//! Where an MP3 starts. Everyone skips a different amount of what encoders put before
//! the music, so the same instant has another time in each program.
//!
//! rekordbox and the players skip nothing, not even the header frame if LAME signed it:
//! for them that is one more frame of silence. FFmpeg signs as `Lavc`, and some as
//! `Lame`, which don't count. Found by comparing with rekordbox's analyses: 48 tracks
//! of 48.

use std::io::{Read, Result, Seek, SeekFrom};

/// The header (`Xing` or `Info`) that takes the place of an MP3's first frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp3Header {
    pub signed_by_lame: bool,
    /// Samples of silence the encoder says it put before the music.
    pub delay: u32,
}

/// Samples an MP3 decoder is late by, which Android's takes out.
const DECODER_DELAY: f64 = 529.0;

impl Mp3Header {
    /// Looks for it from where `source` is, and leaves it there.
    pub fn read(source: &mut (impl Read + Seek + ?Sized)) -> Result<Option<Self>> {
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
            // It comes right after the frame's side information.
            (&mut *source).take(200).read_to_end(&mut frame)?;
        }
        source.seek(SeekFrom::Start(start))?;
        let is_mp3 = matches!(frame[..], [0xFF, second, ..] if second & 0xE6 == 0xE2);
        Ok(if is_mp3 { Self::parse(&frame) } else { None })
    }

    fn parse(frame: &[u8]) -> Option<Self> {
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
        let signature = frame.get(at + 8 + fields..)?;
        Some(Self {
            signed_by_lame: signature.starts_with(b"LAME"),
            // Twelve bits, after the signature and the encoder's settings.
            delay: match signature.get(21..23) {
                Some([high, low]) => u32::from(*high) << 4 | u32::from(*low >> 4),
                _ => 0,
            },
        })
    }

    /// Silence the header frame itself adds for rekordbox, in samples.
    pub fn silence(&self, sample_rate: u32) -> u32 {
        match (self.signed_by_lame, sample_rate) {
            (false, _) => 0,
            (true, 32_000..) => 1152,
            // The older, slower formats have half.
            (true, _) => 576,
        }
    }
}

/// How far ahead rekordbox's clock is of the Android app's, for the same sound of an
/// MP3. The app's player takes out the encoder's silence when it starts a track from
/// the beginning, but not after a jump. This is half way: never more than 7 ms off.
pub fn android_lag_ms(header: Option<Mp3Header>, sample_rate: u32) -> f64 {
    let (silence, delay) =
        header.map_or((0, 0), |header| (header.silence(sample_rate), header.delay));
    let samples = DECODER_DELAY + f64::from(silence) + f64::from(delay) / 2.0;
    samples * 1000.0 / f64::from(sample_rate.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The start of an MP3: ID3 tag, frame header, side information, Info header.
    fn mp3(tag: usize, signed: &[u8]) -> Vec<u8> {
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
        file.resize(file.len() + 21 - signed.len(), 0);
        file.extend([0x24, 0x03, 0xAB]); // 576 samples before, 939 after
        file.extend([0; 400]);
        file
    }

    #[test]
    fn only_the_header_of_lame_takes_time() {
        for tag in [0, 45, 1000] {
            for (signed, expected) in [(b"LAME3.100", 1152), (b"Lavc61.19", 0), (b"Lame3.100", 0)] {
                let mut source = Cursor::new(mp3(tag, signed));
                let header = Mp3Header::read(&mut source).unwrap().unwrap();
                assert_eq!((header.silence(44_100), header.delay), (expected, 576));
                assert_eq!(source.position(), 0);
            }
        }
        for other in [&b""[..], b"fLaC", b"RIFF....WAVEfmt LAME"] {
            assert_eq!(Mp3Header::read(&mut Cursor::new(other)).unwrap(), None);
        }
    }

    #[test]
    fn the_app_hears_everything_a_little_earlier() {
        let header = |signed_by_lame| Mp3Header {
            signed_by_lame,
            delay: 576,
        };
        let lag = |header| (android_lag_ms(header, 44_100) * 10.0).round() / 10.0;
        assert_eq!(lag(None), 12.0);
        assert_eq!(lag(Some(header(false))), 18.5);
        assert_eq!(lag(Some(header(true))), 44.6);
    }
}
