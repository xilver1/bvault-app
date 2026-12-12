//! The build's input types, plus a re-export of the serialized manifest.
//!
//! The manifest itself (`Manifest`/`ManifestEntry`/`Source`) now lives in the
//! leaf `bvault-manifest` crate, so the CLI/transfer can parse it without
//! pulling this crate (and SQLCipher/OpenSSL). It's re-exported here unchanged,
//! so every server-side call site keeps using `bvault_export::Manifest` etc.

pub use bvault_manifest::{Manifest, ManifestEntry, Source};

/// Input to a build.
pub struct ExportInput<'a> {
    /// Every track in the export, with the ids given by [`crate::assign_ids`].
    pub tracks: &'a [ExportTrack],
    /// Playlists as name -> member hashes (each hash also appears in `tracks`).
    pub playlists: &'a [PlaylistInput],
    /// DJ profile name written to `djprofile.nxs`.
    pub profile_name: &'a str,
}

pub struct ExportTrack {
    /// Ties together the PDB row, the ANLZ path and the device-library row. A
    /// track that is already on the stick must keep the id it has there.
    pub id: u32,
    pub hash: String,
    /// Where the audio is, relative to the raw store.
    pub raw_location: String,
}

/// One playlist: a name and its member hashes, in playing order.
pub struct PlaylistInput {
    pub name: String,
    pub hashes: Vec<String>,
}
