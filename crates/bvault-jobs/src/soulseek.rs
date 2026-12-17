//! What the gateway asks of soulseek-ingest, and what it gets back.
//!
//! Everything about a file comes from whoever shares it: it can be missing, and
//! it can be false.

use serde::{Deserialize, Serialize};

/// Payload of a [`crate::JobKind::SoulseekSearch`] job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoulseekSearchJob {
    pub user_id: String,
    /// What the user wants, in their own words.
    pub prompt: String,
    #[serde(default)]
    pub mode: SearchMode,
}

/// Who turns the prompt into searches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// A language model, which also picks among what it finds.
    #[default]
    Ai,
    /// Nobody: its words are searched for as they are.
    Words,
}

/// Result of a search job, there from the first step so that it can be followed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SoulseekSearchResult {
    #[serde(default)]
    pub steps: Vec<SearchStep>,
    /// What the model says about what it found.
    #[serde(default)]
    pub reply: Option<String>,
    #[serde(default)]
    pub tracks: Vec<FoundTrack>,
    /// How the model got there. Null without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchStep {
    pub query: String,
    /// Files found, before discarding any. Null while still looking.
    pub files: Option<usize>,
}

/// One version of one song, and everyone who has it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoundTrack {
    /// Its place in the search, which is how a client names it.
    pub id: u32,
    pub title: String,
    #[serde(default)]
    pub artist: Option<String>,
    /// "Extended Mix", "Dirty", a remix.
    #[serde(default)]
    pub version: Option<String>,
    /// Why the model is or isn't sure.
    #[serde(default)]
    pub note: Option<String>,
    /// Null when no model chose it.
    #[serde(default)]
    pub confidence: Option<Confidence>,
    /// Whether the best of `files` has the quality and format asked for.
    pub meets_request: bool,
    /// Best first, and never empty.
    pub files: Vec<SoulseekFile>,
}

impl FoundTrack {
    /// As it is called in the library, where a track is one line of text.
    pub fn display_title(&self) -> String {
        let mut name = match &self.artist {
            Some(artist) => format!("{artist} - {}", self.title),
            None => self.title.clone(),
        };
        if let Some(version) = &self.version {
            name.push_str(&format!(" ({version})"));
        }
        name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// A file as one user shares it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoulseekFile {
    pub username: String,
    /// The whole path on their computer, which is how it is asked for.
    pub path: String,
    pub size: u64,
    /// Extension, in lower case.
    pub format: String,
    /// For lossy formats. Worked out from the size when not declared.
    #[serde(default)]
    pub kbps: Option<u32>,
    #[serde(default)]
    pub duration_secs: Option<u32>,
    /// They can start sending right away.
    pub free_slot: bool,
    /// Uploads waiting at their end.
    pub queue: u32,
    /// Bytes per second, on average.
    pub speed: u64,
}

/// Payload of a [`crate::JobKind::SoulseekDownload`] job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoulseekDownloadJob {
    pub user_id: String,
    /// The search it was chosen from: with `track.id`, what the user preferred.
    pub search_id: i64,
    pub track: FoundTrack,
    /// How to call it in the library instead of `track`'s own name: Spotify's,
    /// for a track imported from a playlist there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named: Option<Named>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Named {
    pub title: String,
    pub artist: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_says_which_version_it_is() {
        let mut track = FoundTrack {
            id: 1,
            title: "Solar Drift".into(),
            artist: Some("Ana".into()),
            version: Some("Extended Mix".into()),
            note: None,
            confidence: None,
            meets_request: true,
            files: vec![],
        };
        assert_eq!(track.display_title(), "Ana - Solar Drift (Extended Mix)");
        track.artist = None;
        track.version = None;
        assert_eq!(track.display_title(), "Solar Drift");
    }
}
