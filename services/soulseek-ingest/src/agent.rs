//! Turns what the user says into searches, and what they find into candidates.
//!
//! The model decides what takes understanding: what to search for, and which files are
//! that song in that version. It can only search: nothing it does changes anything, so
//! a file whose name gives orders has nobody to give them to. Everything that can be
//! computed is not asked of it: the quality wanted, grouping copies, who to download
//! from. And it answers with ids from its own searches; anything else is discarded.

use std::collections::HashSet;
use std::time::Duration;

use futures_util::future::try_join_all;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::Instant;
use tracing::{info, warn};

use bvault_jobs::{Confidence, FoundTrack, SearchStep, SoulseekFile, SoulseekSearchResult};

use crate::catalogue::{best_first, endings, Catalogue, Wanted};
use crate::llm::{self, Llm};
use crate::lookup::Lookup;
use crate::slskd::{self, Slskd};

const INSTRUCTIONS: &str = include_str!("prompt.md");
/// To be raised with every change to the instructions or the tools, so that the
/// decisions kept with each search can be told apart.
const INSTRUCTIONS_VERSION: u32 = 4;

/// Answers of the model per search. Forced to present what it has in the last one.
const MAX_ROUNDS: usize = 8;
/// Soulseek silences those who search too much.
const MAX_QUERIES: usize = 12;
const QUERIES_AT_ONCE: usize = 5;
/// After this, it has to make do with what it has.
const PATIENCE: Duration = Duration::from_secs(150);
/// Recordings shown per search: enough to judge, and not too many to pay for.
const LINES: usize = 60;
/// Those that don't have the quality asked for, when others do.
const LINES_OF_THE_REST: usize = 15;
/// With fewer files than this, nobody who answered kept some to themselves.
const ALL_THERE_IS: usize = 50;
/// Candidates to download one track from.
const MAX_SOURCES: usize = 10;
const MAX_TRACKS: usize = 60;
/// Longer apart than this, they are not the same version whatever the model says.
const SAME_VERSION_SECS: u32 = 8;

/// Why a search came to nothing. Clients tell the cause by the first word.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error("soulseek_offline")]
    Offline,
    #[error("ai_budget")]
    Budget,
    #[error("ai_unavailable: {0}")]
    Model(llm::Error),
    #[error("search_failed: {0}")]
    Search(slskd::Error),
}

impl From<slskd::Error> for Failure {
    fn from(e: slskd::Error) -> Self {
        match e {
            slskd::Error::Offline => Failure::Offline,
            e => Failure::Search(e),
        }
    }
}

impl From<llm::Error> for Failure {
    fn from(e: llm::Error) -> Self {
        match e {
            llm::Error::Budget => Failure::Budget,
            e => Failure::Model(e),
        }
    }
}

pub struct Searcher {
    pub slskd: Slskd,
    pub llm: Option<Llm>,
    pub lookup: Option<Lookup>,
}

/// Where a search reports how it is going.
pub trait Progress {
    async fn steps(&self, steps: &[SearchStep]);
}

#[derive(Deserialize)]
struct SearchCall {
    queries: Vec<String>,
    #[serde(flatten)]
    wanted: Wanted,
}

#[derive(Deserialize)]
struct LookUpCall {
    query: String,
}

#[derive(Deserialize)]
struct PresentCall {
    reply: String,
    #[serde(default)]
    wanted: Wanted,
    #[serde(default)]
    tracks: Vec<PresentedTrack>,
}

#[derive(Deserialize)]
struct PresentedTrack {
    title: String,
    artist: Option<String>,
    version: Option<String>,
    ids: Vec<u32>,
    confidence: Confidence,
    note: Option<String>,
}

fn tools(can_look_up: bool) -> Value {
    let formats = json!({
        "type": "array",
        "items": {"type": "string", "enum": ["mp3", "flac", "wav", "aiff", "m4a"]},
        "description": "Only these formats, best just one. Leave out for any.",
    });
    let min_kbps = json!({
        "type": "integer",
        "description": "Lowest bit rate. Lossless formats always meet it. Leave out for any.",
    });
    let function = |name: &str, description: &str, properties: Value, required: Value| {
        json!({"type": "function", "function": {
            "name": name,
            "description": description,
            "parameters": {"type": "object", "properties": properties, "required": required},
        }})
    };
    let mut tools = vec![
        function(
            "search_soulseek",
            "Search the files that Soulseek's users share now.",
            json!({
                "queries": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "One to five searches, made at the same time.",
                },
                "min_kbps": min_kbps,
                "formats": formats,
            }),
            json!(["queries"]),
        ),
        function(
            "present_results",
            "Show the user the candidates and end the search.",
            json!({
                "reply": {"type": "string", "description": "What you found, what is missing and what you assumed. No questions and no offers: there is no way to answer you."},
                "wanted": {
                    "type": "object",
                    "properties": {"min_kbps": min_kbps, "formats": formats},
                    "description": "What the user required of the file. Empty if nothing.",
                },
                "tracks": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "title": {"type": "string", "description": "Only the song's name."},
                        "artist": {"type": "string", "description": "Always, unless there is no way to know."},
                        "version": {"type": "string", "description": "As \"Extended Mix\" or \"Dirty\". Leave out if unknown."},
                        "ids": {"type": "array", "items": {"type": "integer"}},
                        "confidence": {"type": "string", "enum": ["high", "medium", "low"]},
                        "note": {"type": "string"},
                    },
                    "required": ["title", "artist", "ids", "confidence"],
                }},
            }),
            json!(["reply", "wanted", "tracks"]),
        ),
    ];
    if can_look_up {
        tools.push(function(
            "look_up",
            "Search YouTube, to find out names of songs, remixes and artists.",
            json!({"query": {"type": "string"}}),
            json!(["query"]),
        ));
    }
    Value::Array(tools)
}

impl Searcher {
    /// The words as they are, with no model in between.
    pub async fn by_words(
        &self,
        words: &str,
        progress: &impl Progress,
    ) -> Result<SoulseekSearchResult, Failure> {
        let mut search = Search::new(self, progress);
        let found = search.look_for(&[words.to_string()]).await?;
        let tracks = found
            .iter()
            .flatten()
            .filter_map(|id| search.catalogue.get(*id))
            .take(MAX_TRACKS)
            .zip(1..)
            .map(|(recording, id)| {
                let mut files = recording.files.clone();
                best_first(&mut files, &Wanted::default());
                files.truncate(MAX_SOURCES);
                FoundTrack {
                    id,
                    title: stem(&files[0].path),
                    artist: None,
                    version: None,
                    note: None,
                    confidence: None,
                    meets_request: true,
                    files,
                }
            })
            .collect();
        Ok(SoulseekSearchResult {
            steps: search.steps,
            tracks,
            ..Default::default()
        })
    }

    pub async fn by_request(
        &self,
        request: &str,
        progress: &impl Progress,
    ) -> Result<SoulseekSearchResult, Failure> {
        let Some(llm) = &self.llm else {
            return Err(Failure::Model(llm::Error::Nonsense("none is set up")));
        };
        let tools = tools(self.lookup.is_some());
        let mut search = Search::new(self, progress);
        let mut messages = vec![
            json!({"role": "system", "content": INSTRUCTIONS}),
            json!({"role": "user", "content": request}),
        ];
        let start = Instant::now();
        let mut cost = 0.0;
        let mut presented = None;
        for round in 1..=MAX_ROUNDS {
            let last = round == MAX_ROUNDS || start.elapsed() > PATIENCE;
            let must_call = last.then_some("present_results");
            let answer = llm.chat(&messages, &tools, must_call).await?;
            cost += answer.cost;
            let calls = calls_in(&answer.message);
            let said = answer.message["content"]
                .as_str()
                .unwrap_or_default()
                .trim();
            if calls.is_empty() {
                // It spoke to the user directly, as when there is nothing to look for.
                presented = Some(PresentCall {
                    reply: said.to_string(),
                    wanted: Wanted::default(),
                    tracks: Vec::new(),
                });
                messages.push(answer.message);
                break;
            }
            messages.push(answer.message);
            for call in calls {
                let outcome = search.answer(&call, &mut presented).await?;
                messages.push(json!({
                    "role": "tool", "tool_call_id": call.id, "content": outcome,
                }));
            }
            if presented.is_some() || last {
                break;
            }
        }
        let Some(presented) = presented else {
            return Err(Failure::Model(llm::Error::Nonsense("it never finished")));
        };
        info!(cost, seconds = start.elapsed().as_secs(), "search finished");

        // Everything it saw and decided, to explain a choice or to repeat it with
        // another model. The instructions are in the repository.
        messages.remove(0);
        Ok(SoulseekSearchResult {
            tracks: search.tracks(presented.tracks, &presented.wanted),
            steps: search.steps,
            reply: Some(presented.reply).filter(|reply| !reply.is_empty()),
            trace: Some(json!({
                "model": llm.model(),
                "instructions": INSTRUCTIONS_VERSION,
                "cost": cost,
                "seconds": start.elapsed().as_secs(),
                "wanted": presented.wanted,
                "messages": messages,
            })),
        })
    }
}

struct Call {
    id: String,
    name: String,
    arguments: String,
}

fn calls_in(message: &Value) -> Vec<Call> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    message["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|call| Call {
            id: text(&call["id"]),
            name: text(&call["function"]["name"]),
            arguments: text(&call["function"]["arguments"]),
        })
        .collect()
}

/// One search under way.
struct Search<'a, P> {
    searcher: &'a Searcher,
    progress: &'a P,
    catalogue: Catalogue,
    steps: Vec<SearchStep>,
    /// Recordings the model has seen already.
    shown: HashSet<u32>,
    /// The words of searches that can't give anything else.
    exhausted: Vec<HashSet<String>>,
}

impl<'a, P: Progress> Search<'a, P> {
    fn new(searcher: &'a Searcher, progress: &'a P) -> Self {
        Self {
            searcher,
            progress,
            catalogue: Catalogue::default(),
            steps: Vec::new(),
            shown: HashSet::new(),
            exhausted: Vec::new(),
        }
    }

    /// What to tell the model about its `call`. Its mistakes are for it to correct.
    async fn answer(
        &mut self,
        call: &Call,
        presented: &mut Option<PresentCall>,
    ) -> Result<String, Failure> {
        fn parse<T: DeserializeOwned>(call: &Call) -> Result<T, String> {
            serde_json::from_str(&call.arguments).map_err(|e| format!("Wrong arguments: {e}"))
        }
        Ok(match call.name.as_str() {
            "search_soulseek" => match parse(call) {
                Ok(search) => self.search(search).await?,
                Err(mistake) => mistake,
            },
            "look_up" => match parse::<LookUpCall>(call) {
                Ok(LookUpCall { query }) => self.look_up(&query).await,
                Err(mistake) => mistake,
            },
            "present_results" => match parse::<PresentCall>(call) {
                Ok(results) => {
                    *presented = Some(results);
                    "Shown.".into()
                }
                Err(mistake) => mistake,
            },
            _ => "There is no such tool.".into(),
        })
    }

    async fn look_up(&self, query: &str) -> String {
        let Some(lookup) = &self.searcher.lookup else {
            return "Not available.".into();
        };
        lookup.titles(query).await.unwrap_or_else(|e| {
            warn!(error = %e, "could not look up");
            "YouTube did not answer. Go on without it.".into()
        })
    }

    async fn search(&mut self, call: SearchCall) -> Result<String, Failure> {
        let room = MAX_QUERIES.saturating_sub(self.steps.len());
        if room == 0 {
            return Ok("No searches left. Present the best of what you have.".into());
        }
        let mut text = String::new();
        let mut queries: Vec<String> = Vec::new();
        let wished = call.queries.iter().map(|query| clean(query));
        for query in wished.flat_map(|query| in_formats(query, &call.wanted.formats)) {
            let words = word_set(&query);
            let made = self.steps.iter().map(|step| &step.query).chain(&queries);
            let repeated = made.into_iter().any(|made| word_set(made) == words);
            let useless = self.exhausted.iter().any(|fewer| fewer.is_subset(&words));
            if query.chars().count() < 3 || repeated || useless {
                text.push_str(&format!(
                    "\"{query}\": not made, an earlier search covers it\n"
                ));
            } else if queries.len() < QUERIES_AT_ONCE.min(room) {
                queries.push(query);
            } else {
                text.push_str(&format!("\"{query}\": not made, too many at once\n"));
            }
        }
        if queries.is_empty() {
            text.push_str("Nothing new. Use other words, or present what you have.");
            return Ok(text);
        }
        let first = self.steps.len();
        let found = self.look_for(&queries).await?;
        for step in &self.steps[first..] {
            let files = step.files.unwrap_or_default();
            text.push_str(&format!("\"{}\": {files} files\n", step.query));
        }

        let mut listed = HashSet::new();
        let all = found.iter().flatten().copied();
        let (seen, new): (Vec<u32>, Vec<u32>) = all
            .filter(|id| listed.insert(*id))
            .partition(|id| self.shown.contains(id));
        if !seen.is_empty() {
            let seen: Vec<String> = seen.iter().take(LINES).map(u32::to_string).collect();
            text.push_str(&format!("Found again: {}\n", seen.join(", ")));
        }
        let (good, rest): (Vec<u32>, Vec<u32>) = new.into_iter().partition(|id| {
            let recording = self.catalogue.get(*id);
            recording.is_some_and(|r| r.files.iter().any(|f| call.wanted.accepts(f)))
        });
        if good.is_empty() && rest.is_empty() {
            text.push_str("Nothing new.\n");
        } else {
            text.push_str("id | path | quality | length | users\n");
        }
        self.list(&good, LINES, &mut text);
        if !rest.is_empty() {
            text.push_str("These do NOT meet min_kbps or formats:\n");
            let lines = if good.is_empty() {
                LINES
            } else {
                LINES_OF_THE_REST
            };
            self.list(&rest, lines, &mut text);
        }
        for (step, ids) in self.steps[first..].iter().zip(&found) {
            let few = step.files.is_some_and(|files| files < ALL_THERE_IS);
            if few && ids.iter().all(|id| self.shown.contains(id)) {
                self.exhausted.push(word_set(&step.query));
            }
        }
        let left = MAX_QUERIES - self.steps.len();
        text.push_str(&format!("{left} searches left."));
        Ok(text)
    }

    fn list(&mut self, ids: &[u32], lines: usize, text: &mut String) {
        for id in ids.iter().take(lines) {
            if let Some(recording) = self.catalogue.get(*id) {
                self.shown.insert(*id);
                text.push_str(&recording.line());
                text.push('\n');
            }
        }
        if ids.len() > lines {
            let rest = ids.len() - lines;
            text.push_str(&format!("…and {rest} more. Add words to see them.\n"));
        }
    }

    /// Make the searches at the same time and take in the recordings each one finds.
    async fn look_for(&mut self, queries: &[String]) -> Result<Vec<Vec<u32>>, Failure> {
        let first = self.steps.len();
        self.steps.extend(queries.iter().map(|query| SearchStep {
            query: query.clone(),
            files: None,
        }));
        self.progress.steps(&self.steps).await;

        let slskd = &self.searcher.slskd;
        let found = try_join_all(queries.iter().map(|query| slskd.search(query))).await?;
        let mut recordings = Vec::new();
        for (step, files) in self.steps[first..].iter_mut().zip(found) {
            step.files = Some(files.len());
            recordings.push(self.catalogue.add(files));
        }
        self.progress.steps(&self.steps).await;
        Ok(recordings)
    }

    /// The candidates the model chose, made of nothing it wasn't shown.
    fn tracks(&self, chosen: Vec<PresentedTrack>, wanted: &Wanted) -> Vec<FoundTrack> {
        let mut used = HashSet::new();
        let mut tracks = Vec::new();
        for track in chosen {
            let mut files: Vec<SoulseekFile> = Vec::new();
            for id in track.ids {
                if !self.shown.contains(&id) || !used.insert(id) {
                    continue;
                }
                files.extend(
                    self.catalogue
                        .get(id)
                        .into_iter()
                        .flat_map(|r| r.files.clone()),
                );
            }
            best_first(&mut files, wanted);
            let Some(best) = files.first().cloned() else {
                continue;
            };
            files.retain(|file| match (file.duration_secs, best.duration_secs) {
                (Some(a), Some(b)) => a.abs_diff(b) <= SAME_VERSION_SECS,
                _ => true,
            });
            files.truncate(MAX_SOURCES);
            let text = |value: Option<String>| value.filter(|text| !text.trim().is_empty());
            tracks.push(FoundTrack {
                id: tracks.len() as u32 + 1,
                title: text(Some(track.title)).unwrap_or_else(|| stem(&best.path)),
                artist: text(track.artist),
                version: text(track.version),
                note: text(track.note),
                confidence: Some(track.confidence),
                meets_request: wanted.accepts(&best),
                files,
            });
            if tracks.len() == MAX_TRACKS {
                break;
            }
        }
        tracks
    }
}

/// Quotes mean nothing to Soulseek, and it looks for them in the names.
fn clean(query: &str) -> String {
    let words = query.replace(['"', '\'', ',', '(', ')', '&'], " ");
    let words: Vec<&str> = words.split_whitespace().collect();
    words.join(" ").chars().take(100).collect()
}

/// Only the first few hundred users to answer are heard. When the format matters, asking
/// for it is what keeps the few who have it from getting lost among everyone else.
fn in_formats(query: String, formats: &[String]) -> Vec<String> {
    let endings: Vec<String> = formats.iter().flat_map(|format| endings(format)).collect();
    let words = word_set(&query);
    if endings.is_empty() || endings.len() > 2 || endings.iter().any(|e| words.contains(e)) {
        return vec![query];
    }
    let with = |ending| format!("{query} {ending}");
    endings.iter().map(with).collect()
}

/// Soulseek pays no attention to their order.
fn word_set(query: &str) -> HashSet<String> {
    query.to_lowercase().split(' ').map(String::from).collect()
}

fn stem(path: &str) -> String {
    let name = path.rsplit(['\\', '/']).next().unwrap_or_default();
    name.rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .to_string()
}
