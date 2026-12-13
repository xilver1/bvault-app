//! What songs are called, according to YouTube: someone has uploaded nearly every
//! remix, and yt-dlp-ingest already knows how to search there.

use std::time::Duration;

use serde::Deserialize;

pub struct Lookup {
    http: reqwest::Client,
    base: String,
    internal_key: String,
}

#[derive(Deserialize)]
struct Video {
    title: String,
    uploader: String,
    duration_secs: Option<u32>,
}

impl Lookup {
    pub fn new(base: &str, internal_key: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: base.trim_end_matches('/').to_string(),
            internal_key: internal_key.to_string(),
        }
    }

    /// One line per video: title, channel and length.
    pub async fn titles(&self, query: &str) -> reqwest::Result<String> {
        let videos: Vec<Video> = self
            .http
            .get(format!("{}/search", self.base))
            .query(&[("q", query), ("limit", "12")])
            .header("X-Internal-Key", &self.internal_key)
            .timeout(Duration::from_secs(20))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if videos.is_empty() {
            return Ok("Nothing found.".into());
        }
        let lines = videos.iter().map(|video| {
            let length = video
                .duration_secs
                .map_or("?".into(), |s| format!("{}:{:02}", s / 60, s % 60));
            let title = video.title.replace(['\n', '\r'], " ");
            format!("{title} | {} | {length}", video.uploader)
        });
        Ok(lines.collect::<Vec<_>>().join("\n"))
    }
}
