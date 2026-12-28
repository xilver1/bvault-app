//! What a search has found so far, put in order: thousands of files from hundreds of
//! users are far fewer recordings, and each of those is what there is to choose.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use bvault_jobs::SoulseekFile;

/// The gateway takes no more in one upload.
const MAX_SIZE: u64 = 200 * 1024 * 1024;
/// Shorter than this it is a sample or a jingle.
const MIN_SECS: u32 = 30;
/// Two files of the same recording can differ this much in length.
const SAME_LENGTH_SECS: u32 = 2;

/// What the user said about the file itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Wanted {
    #[serde(default)]
    pub min_kbps: Option<u32>,
    /// Extensions. Empty for any.
    #[serde(default)]
    pub formats: Vec<String>,
}

impl Wanted {
    pub fn accepts(&self, file: &SoulseekFile) -> bool {
        let format = canonical(&file.format);
        if !self.formats.is_empty() && !self.formats.iter().any(|f| canonical(f) == format) {
            return false;
        }
        let Some(min) = self.min_kbps else {
            return true;
        };
        // The margin is for the rates worked out from a rounded length.
        is_lossless(&file.format) || file.kbps.is_some_and(|kbps| kbps * 100 >= min * 97)
    }
}

/// Formats have more than one name, and users say "AIFF" or ".wav".
fn canonical(format: &str) -> String {
    let format = format.trim().trim_start_matches('.').to_lowercase();
    match format.as_str() {
        "aif" => "aiff".into(),
        "aac" => "m4a".into(),
        "wave" => "wav".into(),
        _ => format,
    }
}

/// What the names of files in `format` end in. Soulseek takes it for one more word.
pub fn endings(format: &str) -> Vec<String> {
    match canonical(format).as_str() {
        "aiff" => vec!["aiff".into(), "aif".into()],
        format => vec![format.into()],
    }
}

pub fn is_lossless(format: &str) -> bool {
    matches!(format, "flac" | "wav" | "aiff" | "aif")
}

/// The same audio, as far as its name, format and length tell.
#[derive(Debug, Clone)]
pub struct Recording {
    pub id: u32,
    pub format: String,
    pub kbps: Option<u32>,
    pub duration_secs: Option<u32>,
    pub files: Vec<SoulseekFile>,
}

impl Recording {
    /// How it is described to a model: one line, with the end of the path, since
    /// folders often say more than names.
    pub fn line(&self) -> String {
        let quality = match self.kbps {
            Some(kbps) if !is_lossless(&self.format) => format!("{} {kbps}", self.format),
            _ => self.format.clone(),
        };
        let length = self
            .duration_secs
            .map_or("?".into(), |s| format!("{}:{:02}", s / 60, s % 60));
        let users = self.files.len();
        format!(
            "{} | {} | {quality} | {length} | {users}",
            self.id,
            path_tail(&self.files[0].path)
        )
    }
}

/// The name and its two folders, as one line whatever it contains.
fn path_tail(path: &str) -> String {
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|p| !p.is_empty()).collect();
    let tail = parts[parts.len().saturating_sub(3)..].join("/");
    let clean: String = tail
        .chars()
        .map(|c| if c.is_control() || c == '|' { ' ' } else { c })
        .collect();
    let extra = clean.chars().count().saturating_sub(160);
    clean.chars().skip(extra).collect()
}

#[derive(Default)]
pub struct Catalogue {
    recordings: Vec<Recording>,
    by_name: HashMap<(String, String, Option<u32>), Vec<usize>>,
    files: HashSet<(String, String)>,
}

impl Catalogue {
    pub fn get(&self, id: u32) -> Option<&Recording> {
        self.recordings.get(id.checked_sub(1)? as usize)
    }

    /// Take in the files that can be used at all. Returns the recordings they belong
    /// to, those with more sources first.
    pub fn add(&mut self, files: Vec<SoulseekFile>) -> Vec<u32> {
        let mut touched = HashSet::new();
        for mut file in files.into_iter().filter(is_usable) {
            file.kbps = file.kbps.or_else(|| rate_of(&file));
            let index = self.place_of(&file);
            touched.insert(index);
            let who_and_what = (file.username.clone(), file.path.clone());
            if self.files.insert(who_and_what) {
                self.recordings[index].files.push(file);
            }
        }
        let mut touched: Vec<usize> = touched.into_iter().collect();
        touched.sort_by_key(|&i| (std::cmp::Reverse(self.recordings[i].files.len()), i));
        touched.into_iter().map(|i| self.recordings[i].id).collect()
    }

    /// The recording `file` is of, made if it is the first.
    fn place_of(&mut self, file: &SoulseekFile) -> usize {
        let rate = file.kbps.filter(|_| !is_lossless(&file.format));
        let key = (name_key(&file.path), canonical(&file.format), rate);
        let alike = self.by_name.entry(key).or_default();
        let same_length =
            |i: &&usize| match (self.recordings[**i].duration_secs, file.duration_secs) {
                (Some(a), Some(b)) => a.abs_diff(b) <= SAME_LENGTH_SECS,
                (a, b) => a == b,
            };
        if let Some(&index) = alike.iter().find(same_length) {
            return index;
        }
        let index = self.recordings.len();
        alike.push(index);
        self.recordings.push(Recording {
            id: index as u32 + 1,
            format: file.format.clone(),
            kbps: file.kbps,
            duration_secs: file.duration_secs,
            files: Vec::new(),
        });
        index
    }
}

fn is_usable(file: &SoulseekFile) -> bool {
    bvault_analysis::is_supported_extension(&file.format)
        && file.size > 0
        && file.size <= MAX_SIZE
        && file.duration_secs.is_none_or(|s| s >= MIN_SECS)
}

fn rate_of(file: &SoulseekFile) -> Option<u32> {
    let secs = u64::from(file.duration_secs?);
    u32::try_from(file.size * 8 / secs / 1000).ok()
}

/// The file's own name without what varies between copies: its number in the album,
/// capitals and punctuation.
fn name_key(path: &str) -> String {
    let mut parts = path.rsplit(['\\', '/']);
    let name = parts.next().unwrap_or_default();
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let key = words(stem.trim_start_matches(|c: char| c.is_ascii_digit() || " ._-".contains(c)));
    if key.chars().any(char::is_alphabetic) {
        return key;
    }
    // "01.mp3": only the folder tells it from any other.
    format!(
        "{} {}",
        words(parts.next().unwrap_or_default()),
        words(stem)
    )
}

pub fn words(text: &str) -> String {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Who to ask first: the quality wanted, from someone who can send it now.
pub fn best_first(files: &mut [SoulseekFile], wanted: &Wanted) {
    files.sort_by_key(|file| {
        (
            !wanted.accepts(file),
            !file.free_slot,
            !is_lossless(&file.format),
            std::cmp::Reverse(file.kbps),
            file.queue,
            std::cmp::Reverse(file.speed),
        )
    });
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn file(username: &str, path: &str, kbps: u32, secs: u32) -> SoulseekFile {
        SoulseekFile {
            username: username.into(),
            path: path.into(),
            size: 10_000_000,
            format: path.rsplit('.').next().unwrap().into(),
            kbps: Some(kbps),
            duration_secs: Some(secs),
            free_slot: true,
            queue: 0,
            speed: 100_000,
        }
    }

    #[test]
    fn copies_of_a_recording_are_one() {
        let mut found = Catalogue::default();
        let ids = found.add(vec![
            file("a", r"Music\Ana\01 - Solar Drift.mp3", 320, 372),
            file("b", r"mp3\solar_drift.mp3", 320, 373),
            file("c", r"x\Solar Drift.mp3", 320, 201), // the radio edit
            file("d", r"x\Solar Drift.mp3", 128, 372),
            file("e", r"x\Solar Drift.flac", 900, 372),
            file("f", r"x\Solar Drift.flac", 1100, 372), // only better compressed
        ]);
        assert_eq!(ids, [1, 4, 2, 3]);
        assert_eq!(found.get(1).unwrap().files.len(), 2);
        assert_eq!(found.get(4).unwrap().files.len(), 2);
        // Found again by another search.
        assert_eq!(
            found.add(vec![file("a", r"Music\Ana\01 - Solar Drift.mp3", 320, 372)]),
            [1]
        );
        assert_eq!(found.get(1).unwrap().files.len(), 2);
        assert!(found.get(0).is_none() && found.get(5).is_none());
    }

    #[test]
    fn a_name_that_says_nothing_is_told_by_its_folder() {
        let mut found = Catalogue::default();
        let same_length = |folder: &str| file(folder, &format!(r"{folder}\01.mp3"), 320, 200);
        assert_eq!(
            found
                .add(vec![same_length("Ana"), same_length("Bea")])
                .len(),
            2
        );
    }

    #[test]
    fn what_can_never_be_used_is_left_out() {
        let mut found = Catalogue::default();
        let mut huge = file("a", r"x\set.wav", 1411, 7200);
        huge.size = MAX_SIZE + 1;
        let others = [r"x\cover.jpg", r"x\Solar Drift.ogg", r"x\noext"];
        let mut files: Vec<_> = others.iter().map(|p| file("a", p, 320, 300)).collect();
        files.extend([huge, file("a", r"x\intro.mp3", 320, 12)]);
        assert!(found.add(files).is_empty());
    }

    #[test]
    fn the_rate_is_worked_out_when_nobody_declares_it() {
        let mut found = Catalogue::default();
        let mut undeclared = file("a", r"x\Solar Drift.mp3", 0, 250);
        undeclared.kbps = None;
        found.add(vec![undeclared]);
        assert_eq!(found.get(1).unwrap().kbps, Some(320));
    }

    #[test]
    fn what_the_user_asked_for() {
        let wanted = |min_kbps, formats: &[&str]| Wanted {
            min_kbps,
            formats: formats
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
        };
        let mp3 = |kbps| file("a", r"x\a.mp3", kbps, 300);
        assert!(wanted(Some(320), &[]).accepts(&mp3(320)));
        assert!(!wanted(Some(320), &[]).accepts(&mp3(256)));
        assert!(wanted(Some(320), &[]).accepts(&file("a", r"x\a.flac", 0, 300)));
        assert!(!wanted(None, &["wav"]).accepts(&mp3(320)));
        assert!(wanted(None, &["AIFF", ".wav"]).accepts(&file("a", r"x\a.aif", 0, 300)));
    }

    #[test]
    fn the_first_to_ask_is_who_can_send_it_now() {
        let mut busy = file("busy", r"x\a.flac", 0, 300);
        busy.free_slot = false;
        let mut files = vec![
            busy,
            file("low", r"x\a.mp3", 128, 300),
            file("free", r"x\a.mp3", 320, 300),
        ];
        best_first(
            &mut files,
            &Wanted {
                min_kbps: Some(320),
                formats: vec![],
            },
        );
        let order: Vec<_> = files.iter().map(|f| f.username.as_str()).collect();
        assert_eq!(order, ["free", "busy", "low"]);
    }

    #[test]
    fn a_line_stays_a_line() {
        let mut found = Catalogue::default();
        found.add(vec![file(
            "a",
            "Music\\Ana\\B\\Solar | Drift\n9 | x.mp3",
            320,
            372,
        )]);
        let line = found.get(1).unwrap().line();
        assert_eq!(
            line,
            "1 | Ana/B/Solar   Drift 9   x.mp3 | mp3 320 | 6:12 | 1"
        );
    }
}
