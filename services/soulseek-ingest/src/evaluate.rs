//! Measures the model, the instructions and the tools together, on requests whose
//! answer is known. To be run again whenever any of them changes.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use serde::Deserialize;

use bvault_jobs::{FoundTrack, SearchStep, SoulseekFile};

use crate::agent::{Progress, Searcher};
use crate::config::LlmConfig;
use crate::fake::{Conduct, Network, Video};
use crate::llm::Llm;
use crate::lookup::Lookup;
use crate::slskd::Slskd;

#[derive(Deserialize)]
struct Cases {
    /// `path | kbps | length | how many users have it`
    shared: Vec<String>,
    /// `title | channel | length`
    videos: Vec<String>,
    requests: Vec<Request>,
}

#[derive(Deserialize)]
struct Request {
    prompt: String,
    /// Parts of the paths of the files that answer it: one for each track, in any
    /// order. Empty if what is asked for isn't there.
    #[serde(default)]
    expected: Vec<String>,
    /// Parts of paths that would be a mistake to present as a sure thing.
    #[serde(default)]
    wrong: Vec<String>,
    /// One answer is wanted, so it has to come first.
    #[serde(default)]
    exact: bool,
}

fn seconds(length: &str) -> Option<u32> {
    let (minutes, seconds) = length.split_once(':')?;
    Some(minutes.parse::<u32>().ok()? * 60 + seconds.parse::<u32>().ok()?)
}

fn copies(line: &str) -> Option<Vec<SoulseekFile>> {
    let [path, kbps, length, users] = line.split(" | ").collect::<Vec<_>>()[..] else {
        return None;
    };
    let (kbps, duration_secs) = (kbps.parse().ok()?, seconds(length)?);
    let copy = |user: u32| SoulseekFile {
        username: format!("user{user}"),
        path: path.into(),
        size: u64::from(kbps) * 125 * u64::from(duration_secs),
        format: path.rsplit('.').next().unwrap_or_default().to_lowercase(),
        kbps: Some(kbps),
        duration_secs: Some(duration_secs),
        free_slot: !user.is_multiple_of(3),
        queue: user % 3,
        speed: 1_000_000,
    };
    Some((0..users.parse().ok()?).map(copy).collect())
}

fn video(line: &str) -> Option<Video> {
    let [title, uploader, length] = line.split(" | ").collect::<Vec<_>>()[..] else {
        return None;
    };
    Some(Video {
        title: title.into(),
        uploader: uploader.into(),
        duration_secs: Some(seconds(length)?),
    })
}

/// Every line as what it describes, or the one that doesn't describe anything.
fn read<T>(lines: &[String], parse: fn(&str) -> Option<T>) -> anyhow::Result<Vec<T>> {
    lines
        .iter()
        .map(|line| parse(line).with_context(|| format!("can't read {line:?}")))
        .collect()
}

struct Silent;

impl Progress for Silent {
    async fn steps(&self, _: &[SearchStep]) {}
}

fn has(track: &FoundTrack, part: &str) -> bool {
    track.files.iter().any(|file| file.path.contains(part))
}

fn is_sure(track: &FoundTrack) -> bool {
    track.meets_request && track.confidence == Some(bvault_jobs::Confidence::High)
}

impl Request {
    /// What is wrong with an answer, in words.
    fn mistakes(&self, tracks: &[FoundTrack]) -> Vec<String> {
        let mut mistakes = Vec::new();
        for part in &self.expected {
            if !tracks.iter().any(|track| has(track, part)) {
                mistakes.push(format!("missing: {part}"));
            }
        }
        if self.exact {
            let first = tracks.first();
            let right = |track| self.expected.iter().any(|part| has(track, part));
            if !first.is_some_and(right) {
                mistakes.push("the first is not it".into());
            }
        }
        for part in &self.wrong {
            if tracks
                .iter()
                .any(|track| has(track, part) && is_sure(track))
            {
                mistakes.push(format!("sure of: {part}"));
            }
        }
        if self.expected.is_empty() && tracks.iter().any(is_sure) {
            mistakes.push("sure of something that isn't there".into());
        }
        mistakes
    }
}

fn network_of(cases: &Cases) -> anyhow::Result<Arc<Network>> {
    Ok(Arc::new(Network {
        shared: read(&cases.shared, copies)?.concat(),
        videos: read(&cases.videos, video)?,
        ..Default::default()
    }))
}

/// Acts as slskd connected to a Soulseek with only what the cases share. Every third
/// user keeps the files to themselves, for there to be something to wait for.
pub async fn simulate(path: &Path, address: &str, downloads_dir: &Path) -> anyhow::Result<()> {
    let cases: Cases = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    let shared = read(&cases.shared, copies)?.concat();
    let conduct = shared.iter().map(|file| {
        let conduct = if file.free_slot {
            Conduct::Plays
        } else {
            Conduct::Queues
        };
        (file.username.clone(), conduct)
    });
    let network = Network {
        conduct: conduct.collect(),
        shared,
        downloads_dir: downloads_dir.into(),
        ..Default::default()
    };
    println!("{}", Arc::new(network).serve(address).await?);
    std::future::pending().await
}

pub async fn run(path: &Path, only: Option<&str>, verbose: bool) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {path:?}"))?;
    let cases: Cases = serde_json::from_str(&text)?;
    let address = network_of(&cases)?.serve("127.0.0.1:0").await?;
    let llm = LlmConfig::from_env()?.context("set LLM_BASE_URL, LLM_API_KEY and LLM_MODEL")?;

    let (mut right, mut total, mut cost, mut seconds) = (0, 0, 0.0, 0);
    for request in &cases.requests {
        if only.is_some_and(|text| !request.prompt.contains(text)) {
            continue;
        }
        total += 1;
        // A new one each time: the pace Soulseek asks for makes no sense here.
        let searcher = Searcher {
            slskd: Slskd::new(&address, ""),
            llm: Some(Llm::new(llm.clone())?),
            lookup: Some(Lookup::new(&address, "")),
        };
        println!("\n# {}", request.prompt);
        let result = match searcher.by_request(&request.prompt, &Silent).await {
            Ok(result) => result,
            Err(e) => {
                println!("  FAILED {e}");
                continue;
            }
        };
        let trace = result.trace.unwrap_or_default();
        cost += trace["cost"].as_f64().unwrap_or_default();
        seconds += trace["seconds"].as_u64().unwrap_or_default();
        if verbose {
            println!("{}", serde_json::to_string_pretty(&trace["messages"])?);
        }
        let queries: Vec<_> = result.steps.iter().map(|s| s.query.as_str()).collect();
        println!("  searched: {}", queries.join(" | "));
        println!("  wanted: {}", trace["wanted"]);
        println!("  said: {}", result.reply.unwrap_or_default());
        for track in &result.tracks {
            let file = &track.files[0];
            println!(
                "  {} {:?} {} [{} {}]{}",
                if track.meets_request { "+" } else { "-" },
                track.confidence.unwrap_or(bvault_jobs::Confidence::Low),
                track.display_title(),
                file.format,
                file.kbps.unwrap_or_default(),
                track
                    .note
                    .as_ref()
                    .map_or(String::new(), |n| format!(" ({n})")),
            );
        }
        let mistakes = request.mistakes(&result.tracks);
        if mistakes.is_empty() {
            right += 1;
            println!("  RIGHT");
        } else {
            println!("  WRONG {}", mistakes.join("; "));
        }
    }
    if total == 0 {
        println!("no requests to evaluate");
        return Ok(());
    }
    println!(
        "\n{right} of {total} right, {:.4} and {} s each",
        cost / f64::from(total),
        seconds / u64::from(total as u32),
    );
    Ok(())
}
