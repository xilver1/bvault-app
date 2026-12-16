//! The content-addressable analysis store.
//!
//! A track's artifacts (its serialized analysis, ANLZ files, ...) live under a
//! directory *derived from the content hash*. Writing is atomic **by marker**:
//! every file is written and fsynced, then a `.complete` marker is written last.
//! So [`ArtifactStore::exists`] is true only for a fully-written, durable bundle
//! — and that presence is the system's entire definition of "analyzed".
//!
//! Crash behaviour is deliberately biased to safety: if a write is interrupted
//! before the marker, `exists` reports false and the (idempotent) job simply
//! re-runs. The failure direction is always "redo", never "falsely analyzed",
//! which is why no directory fsync is needed here.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use tracing::debug;

use crate::{Error, Result};

const MARKER: &str = ".complete";

/// Which analyzer is in use. Raise it when the analyses it made before are wrong and
/// worth redoing: whoever asks for a track again gets it analyzed again.
///
/// - 2: waveforms cover the whole track. Before, they stopped after 12.5 M samples.
/// - 3: waveforms and beat grids like rekordbox's. Before, the grid drifted away from
///   the beat along the track, and the detail waveform had no colour.
/// - 4: whether the sound is as good as the file says (`quality`). Before, it wasn't
///   measured.
/// - 5: Opus converted to MP3 at 48 kHz is told from a real 320. Before, it passed.
pub const REVISION: u32 = 5;

/// Handle to the analysis store. `root` comes from config; artifact locations
/// are derived from the hash, so nothing anywhere records them.
#[derive(Clone)]
pub struct ArtifactStore {
    root: PathBuf,
}

impl ArtifactStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Directory holding `hash`'s artifacts, sharded by leading hex chars so no
    /// single directory grows unbounded.
    fn bundle_dir(&self, hash: &str) -> PathBuf {
        let a = hash.get(0..2).unwrap_or("00");
        let b = hash.get(2..4).unwrap_or("00");
        self.root.join(a).join(b).join(hash)
    }

    /// True iff a fully-written bundle exists for `hash`. This is the sole
    /// "analyzed" signal the gateway filters on — no DB flag involved.
    pub fn exists(&self, hash: &str) -> bool {
        self.bundle_dir(hash).join(MARKER).is_file()
    }

    /// Which version of the analysis wrote `hash`'s bundle; None without one.
    pub fn revision(&self, hash: &str) -> Option<u32> {
        let marker = fs::read_to_string(self.bundle_dir(hash).join(MARKER)).ok()?;
        // Empty in those from before there were revisions.
        Some(marker.trim().parse().unwrap_or(1))
    }

    /// Is there a bundle for `hash`, and from the analyzer in use?
    pub fn is_current(&self, hash: &str) -> bool {
        self.revision(hash).is_some_and(|have| have >= REVISION)
    }

    /// Write a bundle of `(name, bytes)` artifacts for `hash` — atomic by marker
    /// and idempotent: if there is a current bundle already this is a no-op, because
    /// analysis is deterministic. An older bundle is replaced file by file, so it
    /// stays readable throughout.
    pub fn put(&self, hash: &str, files: &[(&str, &[u8])]) -> Result<()> {
        if self.is_current(hash) {
            debug!(hash, "artifact bundle already present; skipping write");
            return Ok(());
        }
        let dir = self.bundle_dir(hash);
        fs::create_dir_all(&dir)?;

        // Write + fsync every artifact before the marker, so the marker can only
        // appear once the bytes behind it are durable.
        for (name, bytes) in files {
            write_durably(&dir, name, bytes)?;
        }

        // Marker last — its presence means "complete".
        write_durably(&dir, MARKER, REVISION.to_string().as_bytes())?;
        debug!(hash, artifacts = files.len(), "wrote artifact bundle");
        Ok(())
    }

    /// Read one named artifact from `hash`'s bundle.
    pub fn get(&self, hash: &str, name: &str) -> Result<Vec<u8>> {
        fs::read(self.bundle_dir(hash).join(name))
            .map_err(|_| Error::NotFound(format!("{hash}/{name}")))
    }

    /// Open one named artifact for streaming (e.g. copying ANLZ at export time).
    pub fn open(&self, hash: &str, name: &str) -> Result<File> {
        File::open(self.bundle_dir(hash).join(name))
            .map_err(|_| Error::NotFound(format!("{hash}/{name}")))
    }

    /// List the artifact names in `hash`'s bundle (excludes the marker).
    pub fn list(&self, hash: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        let dir = self.bundle_dir(hash);
        for entry in fs::read_dir(&dir).map_err(|_| Error::NotFound(hash.to_string()))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name != MARKER {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }
}

/// Appears in full or not at all, taking the place of any previous one.
fn write_durably(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let partial = dir.join(format!("{name}.partial"));
    let mut out = File::create(&partial)?;
    out.write_all(bytes)?;
    out.sync_all()?;
    fs::rename(partial, dir.join(name))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn put_exists_get_list_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let store = ArtifactStore::new(tmp.path());
        let hash = "a1b2c3d4";

        assert!(!store.exists(hash));
        store
            .put(
                hash,
                &[("analysis.json", b"{}"), ("ANLZ0000.DAT", b"\x00\x01")],
            )
            .unwrap();

        assert!(store.exists(hash));
        assert_eq!(store.get(hash, "analysis.json").unwrap(), b"{}");
        assert_eq!(
            store.list(hash).unwrap(),
            vec!["ANLZ0000.DAT", "analysis.json"]
        );
    }

    #[test]
    fn put_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let store = ArtifactStore::new(tmp.path());
        store.put("ff00", &[("a", b"1")]).unwrap();
        // A second put with different bytes is a no-op: the bundle already exists.
        store.put("ff00", &[("a", b"2")]).unwrap();
        assert_eq!(store.get("ff00", "a").unwrap(), b"1");
    }

    #[test]
    fn what_an_older_analyzer_made_is_replaced() {
        let dir = TempDir::new().unwrap();
        let store = ArtifactStore::new(dir.path());
        assert_eq!(store.revision("aabb"), None);
        assert!(!store.is_current("aabb"));

        // The second, and as written before there were revisions.
        for (marker, revision) in [(&b"2"[..], 2), (b"", 1)] {
            store.put("aabb", &[("analysis.json", b"old")]).unwrap();
            fs::write(store.bundle_dir("aabb").join(MARKER), marker).unwrap();
            assert_eq!(store.revision("aabb"), Some(revision));
            assert!(store.exists("aabb") && !store.is_current("aabb"));

            store.put("aabb", &[("analysis.json", b"new")]).unwrap();
            assert!(store.is_current("aabb"));
            assert_eq!(store.get("aabb", "analysis.json").unwrap(), b"new");
            assert_eq!(store.list("aabb").unwrap(), ["analysis.json"]);
            fs::remove_dir_all(store.bundle_dir("aabb")).unwrap();
        }
    }
}
