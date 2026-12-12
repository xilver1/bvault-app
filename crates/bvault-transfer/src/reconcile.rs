use std::sync::Arc;

use anyhow::{Context, Result};
use reqwest::Client;
use tracing::debug;

use bvault_manifest::{Manifest, ManifestEntry, Source};

use crate::sink::{UsbSink, UsbTarget};

pub trait TransferProgress: Send + Sync {
    fn on_start(&self, total_files: usize, total_bytes: u64);
    fn on_file_start(&self, usb_path: &str, size: u64);
    fn on_file_progress(&self, bytes: u64);
    fn on_file_done(&self, usb_path: &str);
    fn on_file_skipped(&self, usb_path: &str);
    fn on_error(&self, usb_path: &str, error: &str);
    fn on_complete(&self);
}

pub struct ReconcileOptions {
    pub base_url: String,
    pub export_id: String,
    /// Where the export is written — a filesystem path (desktop / `--path`) or
    /// an Android SAF tree (phone). The reconcile loop is agnostic to which.
    pub target: UsbTarget,
    pub auth_token: String,
}

/// What a player reads the stick through, and the last file of an export.
const EXPORT_PDB: &str = "PIONEER/rekordbox/export.pdb";

/// The `/`-separated parent of a USB path, or `""` for a root-level file.
fn parent_of(usb_path: &str) -> &str {
    match usb_path.rfind('/') {
        Some(i) => &usb_path[..i],
        None => "",
    }
}

/// Whether the target already has this exact file. Audio is named after its
/// content, so its size is enough; a database is not: it grows in pages of 4096
/// bytes, and after a change it often measures the same.
async fn already_there(sink: &UsbSink, entry: &ManifestEntry) -> Result<bool> {
    if sink.file_len(&entry.usb_path).await? != Some(entry.size) {
        return Ok(false);
    }
    Ok(match &entry.source {
        Source::Raw { .. } => true,
        Source::Staging { hash: None } => false, // a server that doesn't say
        Source::Staging { hash } => sink.checksum(&entry.usb_path).await? == *hash,
    })
}

/// Make the target match the export. Returns how many files couldn't be
/// written; the server keeps the export until there are none.
pub async fn reconcile_export<P: TransferProgress + 'static>(
    opts: ReconcileOptions,
    progress: Arc<P>,
) -> Result<usize> {
    let client = Client::new();
    let sink = UsbSink::new(opts.target);
    let manifest_url = format!("{}/exports/{}/manifest", opts.base_url, opts.export_id);

    // 1. Fetch manifest
    debug!("Fetching manifest from {}", manifest_url);
    let res = client
        .get(&manifest_url)
        .header("Authorization", format!("Bearer {}", opts.auth_token))
        .send()
        .await
        .context("Failed to fetch manifest")?;

    if !res.status().is_success() {
        anyhow::bail!("Failed to fetch manifest: {}", res.status());
    }

    let manifest: Manifest = res.json().await.context("Failed to parse manifest JSON")?;

    let total_files = manifest.entries.len();
    let total_bytes: u64 = manifest.entries.iter().map(|e| e.size).sum();

    progress.on_start(total_files, total_bytes);
    let mut failed = 0;

    for entry in &manifest.entries {
        // Without all of its files the new database would list tracks that
        // aren't there, while the old one still works.
        if entry.usb_path == EXPORT_PDB && failed > 0 {
            progress.on_error(&entry.usb_path, "Not updated: other files are missing");
            failed += 1;
            continue;
        }

        // Ensure the parent directory exists on the target.
        sink.ensure_dir(parent_of(&entry.usb_path))
            .await
            .context("Failed to create directories on USB")?;

        // Desktop only: SAF reports every file absent, and rewrites it.
        if already_there(&sink, entry).await? {
            progress.on_file_skipped(&entry.usb_path);
            continue;
        }

        progress.on_file_start(&entry.usb_path, entry.size);

        let file_url = format!(
            "{}/exports/{}/files/{}",
            opts.base_url, opts.export_id, entry.usb_path
        );

        let mut res = client
            .get(&file_url)
            .header("Authorization", format!("Bearer {}", opts.auth_token))
            .send()
            .await
            .context("Failed to start file download")?;

        if !res.status().is_success() {
            progress.on_error(&entry.usb_path, &format!("HTTP {}", res.status()));
            failed += 1;
            continue;
        }

        let mut writer = match sink.create(&entry.usb_path).await {
            Ok(w) => w,
            Err(e) => {
                progress.on_error(&entry.usb_path, &format!("Open error: {}", e));
                failed += 1;
                continue;
            }
        };

        let mut hasher = bvault_hash::ContentHasher::new();
        let mut checksum = bvault_hash::Checksum::new();
        let mut success = true;

        loop {
            match res.chunk().await {
                Ok(Some(chunk)) => {
                    if let Err(e) = writer.write_all(&chunk).await {
                        progress.on_error(&entry.usb_path, &format!("Write error: {}", e));
                        success = false;
                        break;
                    }
                    hasher.update(&chunk);
                    checksum.update(&chunk);
                    progress.on_file_progress(chunk.len() as u64);
                }
                Ok(None) => break, // EOF
                Err(e) => {
                    progress.on_error(&entry.usb_path, &format!("Network error: {}", e));
                    success = false;
                    break;
                }
            }
        }

        if !success {
            writer.abort().await;
            failed += 1;
            continue;
        }

        let intact = match &entry.source {
            Source::Raw { hash } => *hash == bvault_hash::hash_hex(hasher.finalize()),
            Source::Staging { hash: Some(hash) } => *hash == checksum.finish(),
            Source::Staging { hash: None } => true,
        };
        if !intact {
            progress.on_error(
                &entry.usb_path,
                "Hash mismatch: file corrupted during transfer",
            );
            writer.abort().await;
            failed += 1;
            continue;
        }

        if let Err(e) = writer.commit().await {
            progress.on_error(&entry.usb_path, &format!("Commit error: {}", e));
            failed += 1;
            continue;
        }

        progress.on_file_done(&entry.usb_path);
    }

    // Best-effort server-side cleanup of the staged build, once nobody needs it.
    if failed == 0 {
        let cleanup_url = format!("{}/exports/{}", opts.base_url, opts.export_id);
        let _ = client
            .delete(&cleanup_url)
            .header("Authorization", format!("Bearer {}", opts.auth_token))
            .send()
            .await;
    }

    progress.on_complete();
    Ok(failed)
}
