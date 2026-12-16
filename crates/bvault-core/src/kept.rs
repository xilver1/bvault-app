//! Tracks another program put on a stick, kept as they were.
//!
//! A stick exported by rekordbox holds tracks BeatVault knows nothing about: their
//! audio, their analysis files (waveforms, beat grid, cues) and a row each in
//! `export.pdb`. BeatVault writes `export.pdb` whole on every export, so to keep
//! them it reads each row back ([`crate::reader::read_kept`]) and writes it again
//! ([`crate::PdbBuilder::add_kept_track`]) byte for byte, except for the links to
//! the other tables (artist, album, key...), whose ids change with the new file.
//! Their audio and analysis files stay where they are and are never rewritten.

use serde::{Deserialize, Serialize};

use crate::track::{FileType, TrackAnalysis};

/// The row's fixed part, before its string offsets.
pub(crate) const FIXED: usize = 0x5E;
/// Strings a track row has, each found through a 2-byte offset after [`FIXED`].
pub(crate) const STRINGS: usize = 21;

/// Where a track row links to other tables.
pub(crate) mod link {
    pub const COMPOSER: usize = 0x0C;
    pub const ARTWORK: usize = 0x1C;
    pub const KEY: usize = 0x20;
    pub const ORIGINAL_ARTIST: usize = 0x24;
    pub const LABEL: usize = 0x28;
    pub const REMIXER: usize = 0x2C;
    pub const GENRE: usize = 0x3C;
    pub const ALBUM: usize = 0x40;
    pub const ARTIST: usize = 0x44;
    pub const ID: usize = 0x48;
}

/// Other fields of a track row's fixed part.
pub(crate) mod fixed {
    pub const SAMPLE_RATE: usize = 0x08;
    pub const FILE_SIZE: usize = 0x10;
    pub const BITRATE: usize = 0x30;
    pub const TRACK_NUMBER: usize = 0x34;
    pub const TEMPO: usize = 0x38;
    pub const YEAR: usize = 0x50;
    pub const SAMPLE_DEPTH: usize = 0x52;
    pub const DURATION: usize = 0x54;
}

/// String indexes of a track row.
pub(crate) mod string {
    pub const ANALYZE_PATH: usize = 14;
    pub const TITLE: usize = 17;
    pub const FILE_PATH: usize = 20;
}

/// A track on a stick that BeatVault didn't put there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptTrack {
    /// Its id on the stick, which it keeps: the player's history and the other
    /// program's own files refer to it.
    pub id: u32,
    /// As stored, e.g. `/Contents/Artist/Album/01 Title.mp3`.
    pub path: String,
    pub title: String,
    /// Its analysis file, e.g. `/PIONEER/USBANLZ/P016/0000875E/ANLZ0000.DAT`.
    pub analyze_path: String,
    /// What its links pointed at, by name: the new file gives them new ids.
    pub links: KeptLinks,
    /// The fixed part of the row, links included (rewritten on build).
    pub(crate) fixed: Vec<u8>,
    /// Its strings, encoded as they were.
    pub(crate) strings: Vec<Vec<u8>>,
}

/// The names behind a kept track's links. Empty where it had none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptLinks {
    pub artist: String,
    pub composer: String,
    pub original_artist: String,
    pub remixer: String,
    /// The album's name and its own artist.
    pub album: Option<(String, String)>,
    pub genre: String,
    pub label: String,
    /// As the other program named it, e.g. `Am`.
    pub key: String,
    /// The cover's path on the stick, e.g. `/PIONEER/Artwork/00001/a1.jpg`.
    pub artwork: String,
}

impl KeptTrack {
    /// What the row says about the track, for the files that describe it again
    /// (the device library). Analysis proper stays in its own files.
    pub fn analysis(&self) -> TrackAnalysis {
        let u16_at = |at: usize| u16::from_le_bytes([self.fixed[at], self.fixed[at + 1]]);
        let u32_at =
            |at: usize| u32::from_le_bytes(self.fixed[at..at + 4].try_into().unwrap_or_default());
        let nonzero = |n: u32| (n != 0).then_some(n);
        let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
        let extension = self.path.rsplit_once('.').map_or("", |(_, ext)| ext);
        TrackAnalysis {
            id: self.id,
            file_path: self.path.clone(),
            title: self.title.clone(),
            artist: self.links.artist.clone(),
            album: self.links.album.as_ref().map(|(album, _)| album.clone()),
            genre: some(&self.links.genre),
            label: some(&self.links.label),
            duration_secs: f64::from(u16_at(fixed::DURATION)),
            sample_rate: u32_at(fixed::SAMPLE_RATE),
            bit_depth: u16_at(fixed::SAMPLE_DEPTH),
            bitrate: u32_at(fixed::BITRATE),
            bpm: f64::from(u32_at(fixed::TEMPO)) / 100.0,
            key: None,
            beat_grid: Default::default(),
            waveform: Default::default(),
            cue_points: Vec::new(),
            file_size: u64::from(u32_at(fixed::FILE_SIZE)),
            file_hash: 0,
            year: Some(u16_at(fixed::YEAR)).filter(|y| *y != 0),
            comment: None,
            track_number: nonzero(u32_at(fixed::TRACK_NUMBER)),
            file_type: FileType::from_extension(extension),
            quality: None,
        }
    }

    /// The row again, with these ids for its links.
    pub(crate) fn row(&self, ids: &KeptIds) -> Vec<u8> {
        let mut fixed = self.fixed.clone();
        for (at, id) in [
            (link::COMPOSER, ids.composer),
            (link::ARTWORK, ids.artwork),
            (link::KEY, ids.key),
            (link::ORIGINAL_ARTIST, ids.original_artist),
            (link::LABEL, ids.label),
            (link::REMIXER, ids.remixer),
            (link::GENRE, ids.genre),
            (link::ALBUM, ids.album),
            (link::ARTIST, ids.artist),
            (link::ID, self.id),
        ] {
            fixed[at..at + 4].copy_from_slice(&id.to_le_bytes());
        }
        let mut row = fixed;
        let mut offset = FIXED + STRINGS * 2;
        for s in &self.strings {
            row.extend_from_slice(&(offset as u16).to_le_bytes());
            offset += s.len();
        }
        for s in &self.strings {
            row.extend_from_slice(s);
        }
        row
    }
}

/// The ids a kept track's links get in the file being built.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct KeptIds {
    pub artist: u32,
    pub composer: u32,
    pub original_artist: u32,
    pub remixer: u32,
    pub album: u32,
    pub genre: u32,
    pub label: u32,
    pub key: u32,
    pub artwork: u32,
}
