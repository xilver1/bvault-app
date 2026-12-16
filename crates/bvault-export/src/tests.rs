//! What an export promises the client that writes it to a stick.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use tempfile::TempDir;

use bvault_core::{
    validate_pdb, BeatGrid, CuePoint, FileType, TrackAnalysis, Waveform, WaveformColorEntry,
    WaveformDetail,
};
use bvault_hash::Checksum;
use bvault_store::{ArtifactStore, RawStore};

use crate::{
    assign_ids, build_export, read_pdb, ExportInput, ExportTrack, Manifest, Marks, PlaylistInput,
    Source,
};

const PDB: &str = "PIONEER/rekordbox/export.pdb";

struct Stores {
    dir: TempDir,
    artifacts: ArtifactStore,
    raw: RawStore,
    /// Of every track.
    marks: Marks,
}

impl Stores {
    /// With one analysed track per letter.
    fn with(letters: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let artifacts = ArtifactStore::new(dir.path().join("artifacts"));
        let raw = RawStore::new(dir.path().join("raw"));
        std::fs::create_dir_all(dir.path().join("raw")).unwrap();
        for letter in letters.chars() {
            let bytes = serde_json::to_vec(&analysis(letter)).unwrap();
            artifacts
                .put(&hash(letter), &[("analysis.json", &bytes)])
                .unwrap();
            raw.write(&hash(letter), "mp3", &[letter as u8; 10])
                .unwrap();
        }
        Self {
            dir,
            artifacts,
            raw,
            marks: Marks::default(),
        }
    }

    /// Builds in a staging directory of its own; returns it with the manifest.
    fn export(
        &self,
        known: &HashMap<String, u32>,
        playlists: &[(&str, &str)],
    ) -> (std::path::PathBuf, Manifest) {
        let playlists: Vec<_> = playlists
            .iter()
            .map(|(name, letters)| PlaylistInput {
                name: name.to_string(),
                hashes: letters.chars().map(hash).collect(),
            })
            .collect();
        let hashes: BTreeSet<String> = playlists.iter().flat_map(|p| p.hashes.clone()).collect();
        let tracks: Vec<_> = assign_ids(&hashes, known)
            .unwrap()
            .into_iter()
            .map(|(hash, id)| ExportTrack {
                id,
                raw_location: self.raw.write(&hash, "mp3", &[0; 10]).unwrap(),
                marks: Marks {
                    grid: self.marks.grid,
                    cues: self.marks.cues.clone(),
                },
                hash,
            })
            .collect();
        let input = ExportInput {
            tracks: &tracks,
            playlists: &playlists,
            kept: &[],
            profile_name: "test",
        };
        let staging = TempDir::new_in(self.dir.path()).unwrap().keep();
        let manifest = build_export(&input, &self.artifacts, &self.raw, &staging, &|_| {}).unwrap();
        (staging, manifest)
    }
}

fn hash(letter: char) -> String {
    format!("{:016x}", letter as u32)
}

fn analysis(letter: char) -> TrackAnalysis {
    let entry = WaveformColorEntry {
        red: letter as u8 % 8,
        green: 1,
        blue: 2,
        height: 20,
    };
    TrackAnalysis {
        id: 0,
        file_path: String::new(),
        title: format!("Track {letter}"),
        artist: "Artist".into(),
        album: None,
        genre: None,
        label: None,
        duration_secs: 10.0,
        sample_rate: 44100,
        bit_depth: 16,
        bitrate: 320,
        bpm: 128.0,
        key: None,
        beat_grid: BeatGrid::constant_tempo(128.0, 100.0, 10_000.0),
        waveform: Waveform {
            detail: WaveformDetail {
                entries: vec![entry; 1500],
            },
            ..Default::default()
        },
        cue_points: Vec::new(),
        file_size: 10,
        file_hash: letter as u64,
        year: None,
        comment: None,
        track_number: None,
        file_type: FileType::Mp3,
        quality: None,
    }
}

fn pdb(staging: &Path) -> Vec<u8> {
    std::fs::read(staging.join(PDB)).unwrap()
}

/// Path -> checksum of the analysis files.
fn anlz(manifest: &Manifest) -> HashMap<String, String> {
    let entries = manifest.entries.iter();
    entries
        .filter(|e| e.usb_path.starts_with("PIONEER/USBANLZ/"))
        .map(|e| match &e.source {
            Source::Staging { hash } => (e.usb_path.clone(), hash.clone().unwrap()),
            Source::Raw { .. } => panic!("{} is not audio", e.usb_path),
        })
        .collect()
}

#[test]
fn keeps_known_ids_and_gives_new_ones_after_them() {
    let hashes = BTreeSet::from(["a", "b", "c", "d"].map(String::from));
    // `z` has left the stick, but its files may still be there.
    let known = HashMap::from([("c".into(), 2), ("z".into(), 9)]);
    let ids = assign_ids(&hashes, &known).unwrap();
    let ids: Vec<_> = ids.iter().map(|(h, id)| (h.as_str(), *id)).collect();
    assert_eq!(ids, [("a", 10), ("b", 11), ("c", 2), ("d", 12)]);
}

#[test]
fn rejects_ids_that_would_mix_up_tracks() {
    let hashes = BTreeSet::from(["a".to_string(), "b".to_string()]);
    let ids = |a, b| HashMap::from([("a".to_string(), a), ("b".to_string(), b)]);
    assert!(assign_ids(&hashes, &ids(1, 1)).is_err());
    assert!(assign_ids(&hashes, &ids(0, 1)).is_err());
    let full = HashMap::from([("a".to_string(), u32::MAX)]);
    assert!(assign_ids(&hashes, &full).is_err());
}

#[test]
fn the_database_says_what_was_asked_with_gaps_in_the_ids() {
    let stores = Stores::with("abc");
    let known = HashMap::from([(hash('a'), 300), (hash('c'), 4)]);
    let (staging, manifest) = stores.export(&known, &[("Warm up", "ca"), ("Peak", "bac")]);

    let bytes = pdb(&staging);
    let check = validate_pdb(&bytes);
    assert!(check.valid, "{:?}", check.errors);
    assert!(check.warnings.is_empty(), "{:?}", check.warnings);

    let content = read_pdb(&bytes).unwrap();
    let tracks: Vec<_> = content.tracks.iter().map(|t| (t.id, &*t.path)).collect();
    let path = |l| format!("/Contents/{}.mp3", hash(l));
    assert_eq!(
        tracks,
        [(4, &*path('c')), (300, &*path('a')), (301, &*path('b'))]
    );
    let playlists: Vec<_> = content
        .playlists
        .iter()
        .map(|p| (&*p.name, &p.track_ids[..]))
        .collect();
    assert_eq!(
        playlists,
        [("Peak", &[301, 300, 4][..]), ("Warm up", &[4, 300][..])]
    );

    let files = anlz(&manifest);
    assert_eq!(files.len(), 9);
    assert!(files.contains_key("PIONEER/USBANLZ/P001/0000012C/ANLZ0000.DAT"));
}

#[test]
fn adding_a_playlist_leaves_the_files_of_known_tracks_alone() {
    let stores = Stores::with("abc");
    let (_, before) = stores.export(&HashMap::new(), &[("One", "bc")]);
    let known = HashMap::from([(hash('b'), 1), (hash('c'), 2)]);
    let (_, after) = stores.export(&known, &[("One", "bc"), ("Two", "a")]);

    let (before, after) = (anlz(&before), anlz(&after));
    assert_eq!(after.len(), before.len() + 3);
    for (path, checksum) in before {
        assert_eq!(after[&path], checksum, "{path}");
    }
}

#[test]
fn marks_change_the_databases_and_the_files_of_their_track() {
    let mut stores = Stores::with("a");
    let (plain, _) = stores.export(&HashMap::new(), &[("All", "a")]);
    stores.marks = Marks {
        grid: Some((128.07, 1000.0)),
        cues: vec![CuePoint {
            hot_cue: 1,
            time_ms: 1000.0,
            ..Default::default()
        }],
    };
    let (marked, manifest) = stores.export(&HashMap::new(), &[("All", "a")]);

    // Tempo, as the player's browser reads it: hundredths of a beat per minute.
    let holds = |staging: &Path, tempo: u32| {
        let bytes = pdb(staging);
        bytes.windows(4).any(|w| w == tempo.to_le_bytes())
    };
    assert!(holds(&plain, 12800) && !holds(&plain, 12807));
    assert!(holds(&marked, 12807));

    let dat = anlz(&manifest).into_keys().find(|p| p.ends_with(".DAT"));
    let bytes = std::fs::read(marked.join(dat.unwrap())).unwrap();
    let at = |tag: &[u8]| bytes.windows(4).position(|w| w == tag).unwrap();
    // The grid covers what is before the bar it was placed on: 1000 ms is the third beat.
    let first_beat = &bytes[at(b"PQTZ") + 24..][..8];
    assert_eq!(first_beat, [0, 3, 0x32, 0x07, 0, 0, 0, 63]);
    assert_eq!(bytes[at(b"PCPT") + 15], 1);
}

#[test]
fn checksums_and_sizes_match_the_files() {
    let stores = Stores::with("ab");
    let (staging, manifest) = stores.export(&HashMap::new(), &[("All", "ab")]);
    let mut rendered = 0;
    for entry in &manifest.entries {
        if let Source::Staging { hash } = &entry.source {
            let bytes = std::fs::read(staging.join(&entry.usb_path)).unwrap();
            assert_eq!(entry.size, bytes.len() as u64, "{}", entry.usb_path);
            assert_eq!(hash.as_deref(), Some(&*Checksum::of(&bytes)));
            rendered += 1;
        }
    }
    assert_eq!(rendered, 2 * 3 + 5);
}

#[test]
fn the_database_is_written_last_and_audio_first() {
    let stores = Stores::with("ab");
    let (_, manifest) = stores.export(&HashMap::new(), &[("All", "ab")]);
    let paths: Vec<_> = manifest.entries.iter().map(|e| &*e.usb_path).collect();
    assert!(paths[..2].iter().all(|p| p.starts_with("Contents/")));
    assert!(paths[2..8]
        .iter()
        .all(|p| p.starts_with("PIONEER/USBANLZ/")));
    assert_eq!(*paths.last().unwrap(), PDB);
}

#[test]
fn the_waveforms_reach_the_stick() {
    // They are dropped from memory right after being written; not before.
    let stores = Stores::with("a");
    let (staging, manifest) = stores.export(&HashMap::new(), &[("All", "a")]);
    let ext = anlz(&manifest).into_keys().find(|p| p.ends_with(".EXT"));
    let bytes = std::fs::read(staging.join(ext.unwrap())).unwrap();
    let a = analysis('a');
    let encoded = a.waveform.detail.entries[0].to_bytes().repeat(1500);
    assert!(bytes.windows(encoded.len()).any(|w| w == encoded));
}
