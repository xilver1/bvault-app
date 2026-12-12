//! Transfers to a directory, from a server that only knows how to fail on cue.

use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use tempfile::TempDir;

use bvault_hash::{hash_bytes, hash_hex, Checksum};
use bvault_manifest::{Manifest, ManifestEntry, Source};

use crate::{reconcile_export, ReconcileOptions, TransferProgress, UsbTarget};

const PDB: &str = "PIONEER/rekordbox/export.pdb";
const SONG: &str = "Contents/song.mp3";

/// What the server holds, and what it saw.
#[derive(Default)]
struct Export {
    entries: Vec<ManifestEntry>,
    files: HashMap<String, Vec<u8>>,
    downloads: Vec<String>,
    deleted: bool,
}

impl Export {
    fn with(mut self, path: &str, bytes: &[u8]) -> Self {
        let source = match path.starts_with("Contents/") {
            true => Source::Raw {
                hash: hash_hex(hash_bytes(bytes)),
            },
            false => Source::Staging {
                hash: Some(Checksum::of(bytes)),
            },
        };
        self.entries.push(ManifestEntry {
            usb_path: path.into(),
            size: bytes.len() as u64,
            source,
        });
        self.files.insert(path.into(), bytes.into());
        self
    }
}

type Shared = Arc<Mutex<Export>>;

/// Writes the export to `usb`. Returns the failures and the export afterwards.
async fn transfer(export: Export, usb: &FsPath) -> (usize, Export) {
    let shared: Shared = Arc::new(Mutex::new(export));
    let app = Router::new()
        .route(
            "/exports/{id}/manifest",
            get(|State(s): State<Shared>| async move {
                Json(Manifest {
                    entries: s.lock().unwrap().entries.clone(),
                })
            }),
        )
        .route(
            "/exports/{id}/files/{*path}",
            get(
                |State(s): State<Shared>, Path((_, path)): Path<(String, String)>| async move {
                    let mut s = s.lock().unwrap();
                    s.downloads.push(path.clone());
                    s.files.get(&path).cloned().ok_or(StatusCode::NOT_FOUND)
                },
            ),
        )
        .route(
            "/exports/{id}",
            delete(|State(s): State<Shared>| async move { s.lock().unwrap().deleted = true }),
        )
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let options = ReconcileOptions {
        base_url,
        export_id: "1".into(),
        target: UsbTarget::Fs { root: usb.into() },
        auth_token: String::new(),
    };
    let failed = reconcile_export(options, Arc::new(Quiet)).await.unwrap();
    server.abort();
    let export = std::mem::take(&mut *shared.lock().unwrap());
    (failed, export)
}

struct Quiet;

impl TransferProgress for Quiet {
    fn on_start(&self, _: usize, _: u64) {}
    fn on_file_start(&self, _: &str, _: u64) {}
    fn on_file_progress(&self, _: u64) {}
    fn on_file_done(&self, _: &str) {}
    fn on_file_skipped(&self, _: &str) {}
    fn on_error(&self, _: &str, _: &str) {}
    fn on_complete(&self) {}
}

fn read(usb: &TempDir, path: &str) -> Vec<u8> {
    std::fs::read(usb.path().join(path)).unwrap()
}

#[tokio::test]
async fn a_changed_database_of_the_same_size_is_written() {
    let usb = TempDir::new().unwrap();
    let export = |pdb| Export::default().with(SONG, b"music").with(PDB, pdb);

    let (failed, first) = transfer(export(b"one playlist "), usb.path()).await;
    assert_eq!((failed, first.deleted), (0, true));

    let (failed, second) = transfer(export(b"two playlists"), usb.path()).await;
    assert_eq!(failed, 0);
    assert_eq!(read(&usb, PDB), b"two playlists");
    assert_eq!(second.downloads, [PDB], "the audio was already there");

    let (_, third) = transfer(export(b"two playlists"), usb.path()).await;
    assert!(third.downloads.is_empty(), "nothing had changed");
}

#[tokio::test]
async fn files_without_a_checksum_are_always_written() {
    let usb = TempDir::new().unwrap();
    for pdb in [b"old", b"new"] {
        let mut export = Export::default().with(PDB, pdb);
        export.entries[0].source = Source::Staging { hash: None };
        transfer(export, usb.path()).await;
    }
    assert_eq!(read(&usb, PDB), b"new");
}

#[tokio::test]
async fn a_failed_file_keeps_the_old_database_and_the_export() {
    let usb = TempDir::new().unwrap();
    transfer(Export::default().with(PDB, b"old"), usb.path()).await;

    let mut export = Export::default().with(SONG, b"music").with(PDB, b"new");
    export.files.remove(SONG);
    let (failed, export) = transfer(export, usb.path()).await;
    assert_eq!(failed, 2);
    assert!(!export.deleted, "still needed to try again");
    assert_eq!(read(&usb, PDB), b"old");
}

#[tokio::test]
async fn a_file_damaged_on_the_way_is_not_kept() {
    let usb = TempDir::new().unwrap();
    for path in [SONG, PDB] {
        let mut export = Export::default().with(path, b"intact");
        export.files.insert(path.into(), b"broken".to_vec());
        let (failed, _) = transfer(export, usb.path()).await;
        assert_eq!(failed, 1);
        assert!(!usb.path().join(path).exists(), "{path}");
    }
}
