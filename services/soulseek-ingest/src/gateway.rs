//! What only the gateway does: adding a track to a library, and ending a job that
//! leaves one, so that it gets to its playlists.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::multipart::{Form, Part};
use reqwest::{RequestBuilder, Response};
use serde::Deserialize;
use serde_json::json;

use bvault_jobs::{FoundTrack, Named};

pub struct Gateway {
    http: reqwest::Client,
    base: String,
    internal_key: String,
}

impl Gateway {
    pub fn new(base: &str, internal_key: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: base.trim_end_matches('/').to_string(),
            internal_key: internal_key.to_string(),
        }
    }

    async fn send(&self, request: RequestBuilder, user_id: &str) -> Result<Response> {
        let mut request = request
            .header("X-Internal-Key", &self.internal_key)
            .header("X-User-Id", user_id);
        if let Some(traceparent) = bvault_telemetry::current_traceparent() {
            request = request.header(bvault_telemetry::TRACEPARENT, traceparent);
        }
        Ok(request.send().await?.error_for_status()?)
    }

    /// Returns the hash the track is known by.
    /// Called as `named` says if it is there, else as `track` is.
    pub async fn upload(
        &self,
        user_id: &str,
        track: &FoundTrack,
        named: Option<&Named>,
        file: &Path,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct Uploaded {
            hash: String,
        }
        let extension = file.extension().and_then(|e| e.to_str()).unwrap_or("mp3");
        let content = tokio::fs::File::open(file).await?;
        let size = content.metadata().await?.len();
        // In this order: the gateway takes the fields as they come.
        let (title, artist) = match named {
            Some(named) => (named.title.clone(), named.artist.clone()),
            None => (track.display_title(), track.artist.clone()),
        };
        let mut form = Form::new().text("title", title);
        if let Some(artist) = artist {
            form = form.text("artist", artist);
        }
        // Only the extension of the name is used, and theirs could be anything.
        let part = Part::stream_with_length(content, size).file_name(format!(
            "{}.{}",
            track.id,
            extension.to_lowercase()
        ));
        let request = self
            .http
            .post(format!("{}/ingest/upload", self.base))
            .timeout(Duration::from_secs(300))
            .multipart(form.part("file", part));
        let uploaded: Uploaded = self
            .send(request, user_id)
            .await
            .context("uploading the track")?
            .json()
            .await?;
        Ok(uploaded.hash)
    }

    /// The job left a track, which joins the playlists it was asked for.
    pub async fn report(&self, user_id: &str, job_id: i64, hash: &str) -> Result<()> {
        let request = self
            .http
            .post(format!("{}/internal/jobs/{job_id}", self.base))
            .timeout(Duration::from_secs(30))
            .json(&json!({"ok": true, "result": {"hash": hash}}));
        self.send(request, user_id)
            .await
            .context("reporting the job")?;
        Ok(())
    }
}
