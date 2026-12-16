//! The build's input types, plus a re-export of the serialized manifest.
//!
//! The manifest itself (`Manifest`/`ManifestEntry`/`Source`) now lives in the
//! leaf `bvault-manifest` crate, so the CLI/transfer can parse it without
//! pulling this crate (and SQLCipher/OpenSSL). It's re-exported here unchanged,
//! so every server-side call site keeps using `bvault_export::Manifest` etc.

use bvault_core::{CuePoint, KeptTrack};

pub use bvault_manifest::{Manifest, ManifestEntry, Source};

/// Input to a build.
pub struct ExportInput<'a> {
    /// Every track in the export, with the ids given by [`crate::assign_ids`].
    pub tracks: &'a [ExportTrack],
    /// Playlists as name -> member hashes (each hash also appears in `tracks`),
    /// or [`kept_member`]s.
    pub playlists: &'a [PlaylistInput],
    /// Tracks another program put on the stick, written back as they were. Their
    /// audio and analysis files are already there and aren't part of the build.
    pub kept: &'a [KeptTrack],
    /// DJ profile name written to `djprofile.nxs`.
    pub profile_name: &'a str,
}

#[derive(Default)]
pub struct Marks {
    /// Tempo, and where some bar starts, in milliseconds. None is the analysis' own.
    pub grid: Option<(f64, f64)>,
    pub cues: Vec<CuePoint>,
}

pub struct ExportTrack {
    /// Ties together the PDB row, the ANLZ path and the device-library row. A
    /// track that is already on the stick must keep the id it has there.
    pub id: u32,
    pub hash: String,
    /// Where the audio is, relative to the raw store.
    pub raw_location: String,
    /// What its owner put on top of the analysis.
    pub marks: Marks,
}

/// How a playlist names a kept track among its hashes: `kept:<id on the stick>`.
pub fn kept_member(id: u32) -> String {
    format!("kept:{id}")
}

/// The id on the stick of a playlist member that names a kept track.
pub fn kept_id(member: &str) -> Option<u32> {
    member.strip_prefix("kept:")?.parse().ok()
}

/// One playlist: a name and its member hashes, in playing order.
pub struct PlaylistInput {
    pub name: String,
    pub hashes: Vec<String>,
}
