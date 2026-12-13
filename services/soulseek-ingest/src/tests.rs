//! The client, the agent and the downloader against a network that misbehaves.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use bvault_jobs::{Confidence, FoundTrack, SearchStep, SoulseekFile};

use crate::agent::{self, Progress, Searcher};
use crate::catalogue::tests::file;
use crate::config::LlmConfig;
use crate::download::{Downloader, Failure, Patience};
use crate::fake::{beats, Conduct, Network};
use crate::llm::Llm;
use crate::slskd::Slskd;

/// A model that says what it is told to, one answer per request.
#[derive(Default)]
struct Script {
    answers: Mutex<Vec<(StatusCode, Value)>>,
    asked: Mutex<Vec<Value>>,
}

impl Script {
    async fn serve(answers: Vec<(StatusCode, Value)>) -> (Arc<Self>, Llm) {
        let script = Arc::new(Self {
            answers: Mutex::new(answers),
            ..Default::default()
        });
        async fn chat(
            State(script): State<Arc<Script>>,
            Json(request): Json<Value>,
        ) -> (StatusCode, Json<Value>) {
            script.asked.lock().unwrap().push(request);
            let (status, answer) = script.answers.lock().unwrap().remove(0);
            (status, Json(answer))
        }
        let router = Router::new()
            .route("/v1/chat/completions", post(chat))
            .with_state(script.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let llm = Llm::new(LlmConfig {
            base_url,
            api_key: "key".into(),
            model: "model".into(),
            reasoning_effort: None,
            ca_file: None,
        });
        (script, llm.unwrap())
    }

    /// What the model was told last, as the outcome of its call.
    fn last_outcome(&self) -> String {
        let asked = self.asked.lock().unwrap();
        let messages = asked.last().unwrap()["messages"].as_array().unwrap();
        messages.last().unwrap()["content"].as_str().unwrap().into()
    }
}

fn call(name: &str, arguments: Value) -> (StatusCode, Value) {
    let function = json!({"name": name, "arguments": arguments.to_string()});
    let calls = json!([{"id": "c", "type": "function", "function": function}]);
    let message = json!({"role": "assistant", "content": null, "tool_calls": calls});
    (StatusCode::OK, json!({"choices": [{"message": message}]}))
}

#[derive(Default)]
struct Steps(Mutex<Vec<Vec<SearchStep>>>);

impl Progress for Steps {
    async fn steps(&self, steps: &[SearchStep]) {
        self.0.lock().unwrap().push(steps.to_vec());
    }
}

fn some_files() -> Vec<SoulseekFile> {
    vec![
        file(
            "ana",
            r"Music\Colombo - Solar Drift (Yellowstone Remix).mp3",
            320,
            372,
        ),
        file(
            "bea",
            r"x\Colombo - Solar Drift (Yellowstone Remix).mp3",
            320,
            372,
        ),
        file("carl", r"x\Colombo - Solar Drift.mp3", 320, 300),
        file(
            "dan",
            r"x\Colombo - Solar Drift (Yellowstone Remix).mp3",
            128,
            372,
        ),
    ]
}

async fn searcher(network: Network, llm: Option<Llm>) -> (Arc<Network>, Searcher) {
    let network = Arc::new(network);
    let address = network.clone().serve("127.0.0.1:0").await.unwrap();
    let searcher = Searcher {
        slskd: Slskd::new(&address, "key"),
        llm,
        lookup: None,
    };
    (network, searcher)
}

fn sharing(shared: Vec<SoulseekFile>) -> Network {
    Network {
        shared,
        ..Default::default()
    }
}

#[tokio::test]
async fn words_are_searched_as_they_are() {
    let (network, searcher) = searcher(sharing(some_files()), None).await;
    let steps = Steps::default();
    let found = searcher
        .by_words("solar -yellowstone", &steps)
        .await
        .unwrap();
    assert_eq!(*network.searches.lock().unwrap(), ["solar -yellowstone"]);
    assert_eq!(found.tracks.len(), 1);
    assert_eq!(found.tracks[0].title, "Colombo - Solar Drift");
    assert_eq!(found.tracks[0].confidence, None);

    let steps = steps.0.into_inner().unwrap();
    assert_eq!(steps[0][0].files, None);
    assert_eq!(steps[1][0].files, Some(1));
}

#[tokio::test]
async fn the_model_searches_and_only_shows_what_it_saw() {
    let present = json!({
        "reply": "Es este.",
        "wanted": {"min_kbps": 320},
        "tracks": [
            {"title": "Solar Drift", "artist": "Colombo", "version": "Yellowstone Remix",
             "ids": [1, 2], "confidence": "high", "note": ""},
            {"title": "Invented", "ids": [77], "confidence": "high"},
            {"title": "Again", "ids": [1], "confidence": "low"},
        ],
    });
    let (script, llm) = Script::serve(vec![
        call(
            "search_soulseek",
            json!({"queries": ["Colombo \"Solar Drift\""], "min_kbps": 320}),
        ),
        call("present_results", present),
    ])
    .await;
    let (_, searcher) = searcher(sharing(some_files()), Some(llm)).await;
    let found = searcher
        .by_request("el de Colombo", &Steps::default())
        .await
        .unwrap();

    let seen = script.last_outcome();
    assert!(
        seen.starts_with("\"Colombo Solar Drift\": 4 files"),
        "{seen}"
    );
    let (good, rest) = seen.split_once("do NOT meet").unwrap();
    assert!(
        good.contains("mp3 320") && !good.contains("mp3 128"),
        "{seen}"
    );
    assert!(rest.contains("mp3 128"), "{seen}");

    // Recording 2 is the original, a minute shorter: not the version of the first.
    assert_eq!(found.tracks.len(), 1);
    let track = &found.tracks[0];
    assert_eq!(
        track.display_title(),
        "Colombo - Solar Drift (Yellowstone Remix)"
    );
    assert_eq!(
        (track.confidence, track.meets_request),
        (Some(Confidence::High), true)
    );
    assert_eq!(track.note, None);
    let users: Vec<_> = track.files.iter().map(|f| f.username.as_str()).collect();
    assert_eq!(users, ["ana", "bea"]);
    assert_eq!(found.reply.as_deref(), Some("Es este."));
}

#[tokio::test]
async fn a_model_that_goes_on_forever_is_made_to_finish() {
    let mut answers: Vec<_> = (0..7)
        .map(|i| {
            call(
                "search_soulseek",
                json!({"queries": [format!("colombo {i}")]}),
            )
        })
        .collect();
    answers.push(call(
        "present_results",
        json!({"reply": "Nada.", "wanted": {}, "tracks": []}),
    ));
    let (script, llm) = Script::serve(answers).await;
    let (_, searcher) = searcher(sharing(vec![]), Some(llm)).await;
    let found = searcher
        .by_request("algo", &Steps::default())
        .await
        .unwrap();
    assert!(found.tracks.is_empty());
    let asked = script.asked.lock().unwrap();
    assert_eq!(asked[6]["tool_choice"], "auto");
    assert_eq!(
        asked[7]["tool_choice"]["function"]["name"],
        "present_results"
    );
}

#[tokio::test]
async fn searches_that_can_give_nothing_new_are_not_made() {
    let (script, llm) = Script::serve(vec![
        call("search_soulseek", json!({"queries": ["solar drift"]})),
        call(
            "search_soulseek",
            json!({"queries": ["Drift Solar", "colombo drift solar", "solar"]}),
        ),
        call(
            "present_results",
            json!({"reply": "", "wanted": {}, "tracks": []}),
        ),
    ])
    .await;
    let (network, searcher) = searcher(sharing(some_files()), Some(llm)).await;
    searcher
        .by_request("algo", &Steps::default())
        .await
        .unwrap();
    assert_eq!(*network.searches.lock().unwrap(), ["solar drift", "solar"]);
    assert!(script.last_outcome().contains("\"Drift Solar\": not made"));
}

#[tokio::test]
async fn a_format_is_one_more_word_to_search_for() {
    let (_, llm) = Script::serve(vec![
        call(
            "search_soulseek",
            json!({"queries": ["solar wav", "drift"], "formats": ["wav"]}),
        ),
        call(
            "search_soulseek",
            json!({"queries": ["solar"], "formats": ["aiff"]}),
        ),
        call(
            "search_soulseek",
            json!({"queries": ["solar"], "formats": ["mp3", "flac", "wav"]}),
        ),
        call(
            "present_results",
            json!({"reply": "", "wanted": {}, "tracks": []}),
        ),
    ])
    .await;
    let (network, searcher) = searcher(sharing(some_files()), Some(llm)).await;
    searcher
        .by_request("algo", &Steps::default())
        .await
        .unwrap();
    let mut made = network.searches.lock().unwrap().clone();
    made[..2].sort();
    made[2..4].sort();
    assert_eq!(
        made,
        ["drift wav", "solar wav", "solar aif", "solar aiff", "solar"]
    );
}

#[tokio::test]
async fn its_mistakes_are_told_to_the_model() {
    let (script, llm) = Script::serve(vec![
        call("search_soulseek", json!({"queries": "not a list"})),
        call("present_results", json!({"reply": "Nada.", "tracks": []})),
    ])
    .await;
    let (_, searcher) = searcher(sharing(vec![]), Some(llm)).await;
    searcher
        .by_request("algo", &Steps::default())
        .await
        .unwrap();
    assert!(script.last_outcome().starts_with("Wrong arguments"));
}

#[tokio::test]
async fn each_failure_says_whose_it_is() {
    let budget = json!({"error": {"message": "Budget has been exceeded! Current cost: 5.1"}});
    let (_, llm) = Script::serve(vec![(StatusCode::UNPROCESSABLE_ENTITY, budget)]).await;
    let (_, with_no_money) = searcher(sharing(vec![]), Some(llm)).await;
    let error = with_no_money.by_request("algo", &Steps::default()).await;
    assert_eq!(error.unwrap_err().to_string(), "ai_budget");

    let (_, with_no_model) = searcher(sharing(vec![]), None).await;
    let error = with_no_model.by_request("algo", &Steps::default()).await;
    assert!(matches!(error, Err(agent::Failure::Model(_))));

    let offline = Network {
        offline: true,
        ..Default::default()
    };
    let (_, offline) = searcher(offline, None).await;
    let error = offline.by_words("algo", &Steps::default()).await;
    assert_eq!(error.unwrap_err().to_string(), "soulseek_offline");
}

fn a_track(files: Vec<SoulseekFile>) -> FoundTrack {
    FoundTrack {
        id: 1,
        title: "Solar Drift".into(),
        artist: None,
        version: None,
        note: None,
        confidence: None,
        meets_request: true,
        files,
    }
}

fn impatient() -> Patience {
    Patience {
        in_queue: Duration::from_millis(60),
        in_last_queue: Duration::from_secs(1),
        stalled: Duration::from_millis(500),
        poll: Duration::from_millis(15),
    }
}

/// Ask `users`, in order, for a wav of eight seconds.
async fn get(
    users: &[&str],
    conduct: Vec<(&str, Conduct)>,
) -> (Result<Vec<u8>, Failure>, Vec<String>) {
    let directory = tempfile::tempdir().unwrap();
    let conduct: HashMap<_, _> = conduct
        .into_iter()
        .map(|(u, c)| (u.to_string(), c))
        .collect();
    let network = Arc::new(Network {
        conduct,
        downloads_dir: directory.path().into(),
        ..Default::default()
    });
    let slskd = Slskd::new(&network.clone().serve("127.0.0.1:0").await.unwrap(), "key");
    let downloader = Downloader {
        slskd: &slskd,
        downloads_dir: directory.path(),
        patience: impatient(),
    };
    let files = users.iter().map(|u| file(u, r"x\Solar Drift.wav", 0, 8));
    let outcome = downloader.get(&a_track(files.collect()), "job-1").await;
    let content = outcome.map(|path| std::fs::read(path).unwrap());
    let asked = network.asked.lock().unwrap().clone();
    (content, asked)
}

#[tokio::test]
async fn whoever_fails_is_followed_by_the_next() {
    let (outcome, asked) = get(
        &["offline", "fails", "lies", "good", "spare"],
        vec![
            ("fails", Conduct::Fails),
            ("lies", Conduct::Sends(b"not audio".to_vec())),
            ("good", Conduct::Sends(beats(8))),
            ("spare", Conduct::Sends(beats(8))),
        ],
    )
    .await;
    assert!(outcome.unwrap() == beats(8));
    assert_eq!(asked, ["offline", "fails", "lies", "good"]);
}

#[tokio::test]
async fn a_queue_is_waited_in_only_when_nobody_else_is_left() {
    let queues = vec![("queues", Conduct::Queues)];
    let (outcome, asked) = get(&["queues", "offline"], queues).await;
    assert_eq!(outcome, Err(Failure::NoSource(2)));
    assert_eq!(asked, ["queues", "offline"]);
}

#[tokio::test]
async fn the_place_in_a_queue_is_kept_while_others_are_tried() {
    // More looks than fit in the first wait, and far fewer than in the second.
    let conduct = vec![
        ("waits", Conduct::Waits(6, beats(8))),
        ("fails", Conduct::Fails),
    ];
    let (outcome, asked) = get(&["waits", "fails"], conduct).await;
    assert!(outcome.unwrap() == beats(8));
    assert_eq!(asked, ["waits", "fails"]);
}

#[tokio::test]
async fn a_file_that_is_not_what_it_says_is_told_apart_from_none() {
    let lies = vec![("lies", Conduct::Sends(b"not audio".to_vec()))];
    let (outcome, _) = get(&["lies", "offline"], lies).await;
    assert!(matches!(outcome, Err(Failure::Unfit(_))));
}

#[tokio::test]
async fn with_no_session_nobody_is_to_blame() {
    let network = Network {
        offline: true,
        ..Default::default()
    };
    let address = Arc::new(network).serve("127.0.0.1:0").await.unwrap();
    let downloader = Downloader {
        slskd: &Slskd::new(&address, "key"),
        downloads_dir: std::path::Path::new("nowhere"),
        patience: impatient(),
    };
    let track = a_track(vec![file("ana", r"x\Solar Drift.wav", 0, 8)]);
    let outcome = downloader.get(&track, "job-1").await;
    assert_eq!(outcome, Err(Failure::Offline));
}
