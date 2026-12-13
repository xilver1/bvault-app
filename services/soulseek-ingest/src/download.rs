//! Gets one track from whoever will send it.
//!
//! People turn off their computers, have queues of days and share files that aren't
//! what they say, so each source gets a short chance and the next one is tried. Only if
//! nobody sends it at once is it worth waiting in someone's queue.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::time::{sleep, Instant};
use tracing::{info, warn};
use uuid::Uuid;

use bvault_jobs::{FoundTrack, SoulseekFile};

use crate::quality;
use crate::slskd::{self, Slskd};

/// Decoding is all the work there is here. The rest is waiting for others.
static DECODING: Semaphore = Semaphore::const_new(2);

#[derive(Debug, Clone)]
pub struct Patience {
    /// In a queue, while there is someone else to ask.
    pub in_queue: Duration,
    /// In the best queue, when nobody sent it at once.
    pub in_last_queue: Duration,
    /// Without receiving anything, once started.
    pub stalled: Duration,
    pub poll: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            in_queue: Duration::from_secs(60),
            in_last_queue: Duration::from_secs(45 * 60),
            stalled: Duration::from_secs(60),
            poll: Duration::from_secs(1),
        }
    }
}

/// Why nobody's file was of use. Clients tell the cause by the first word.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Failure {
    #[error("soulseek_offline")]
    Offline,
    /// The users are gone, refused, or never got to it.
    #[error("no_source: {0} tried")]
    NoSource(usize),
    /// At least one arrived, and none was what it claimed.
    #[error("{0}")]
    Unfit(quality::Problem),
}

/// What became of asking one user.
enum Attempt {
    Arrived(PathBuf),
    /// Still waiting for a turn.
    Queued,
    Failed,
}

/// A file asked of someone.
struct Request<'a> {
    file: &'a SoulseekFile,
    batch: Uuid,
    /// Where it will be left, inside the downloads directory.
    destination: String,
}

pub struct Downloader<'a> {
    pub slskd: &'a Slskd,
    pub downloads_dir: &'a Path,
    pub patience: Patience,
}

impl Downloader<'_> {
    /// Leaves the file inside `folder`, a name of its own in the downloads directory,
    /// which is the caller's to delete.
    pub async fn get(&self, track: &FoundTrack, folder: &str) -> Result<PathBuf, Failure> {
        let mut place = None;
        let outcome = self.try_everyone(track, folder, &mut place).await;
        if let Some(request) = place {
            self.forget(&request).await;
        }
        outcome
    }

    /// `place` is the best queue found, kept while the others are tried: to ask again
    /// later would be to start from its end.
    async fn try_everyone<'a>(
        &self,
        track: &'a FoundTrack,
        folder: &str,
        place: &mut Option<Request<'a>>,
    ) -> Result<PathBuf, Failure> {
        let mut unfit = None;
        for (i, file) in track.files.iter().enumerate() {
            let Some(request) = self.ask(file, format!("{folder}/{i}")).await? else {
                continue;
            };
            let attempt = self.follow(&request, self.patience.in_queue).await;
            if matches!(attempt, Attempt::Queued) && place.is_none() {
                *place = Some(request);
                continue;
            }
            self.forget(&request).await;
            if let Attempt::Arrived(path) = attempt {
                match self.check(path, file).await {
                    Ok(path) => return Ok(path),
                    Err(problem) => unfit = Some(problem),
                }
            }
        }
        if let Some(request) = place {
            let attempt = self.follow(request, self.patience.in_last_queue).await;
            if let Attempt::Arrived(path) = attempt {
                match self.check(path, request.file).await {
                    Ok(path) => return Ok(path),
                    Err(problem) => unfit = Some(problem),
                }
            }
        }
        Err(unfit.map_or(Failure::NoSource(track.files.len()), Failure::Unfit))
    }

    async fn check(&self, path: PathBuf, file: &SoulseekFile) -> Result<PathBuf, quality::Problem> {
        let _turn = DECODING.acquire().await; // it is never closed
        let declared = file.clone();
        let decoding =
            tokio::task::spawn_blocking(move || quality::check(&path, &declared).map(|()| path));
        let checked = decoding
            .await
            .unwrap_or_else(|e| Err(quality::Problem::Unreadable(e.to_string())));
        if let Err(problem) = &checked {
            info!(format = file.format, kbps = file.kbps, %problem, "discarded a file");
        }
        checked
    }

    /// Null if there is no asking them.
    async fn ask<'a>(
        &self,
        file: &'a SoulseekFile,
        destination: String,
    ) -> Result<Option<Request<'a>>, Failure> {
        match self.slskd.enqueue(file, &destination).await {
            Ok(batch) => Ok(Some(Request {
                file,
                batch,
                destination,
            })),
            Err(slskd::Error::Offline) => Err(Failure::Offline),
            Err(e) => {
                info!(error = %e, "a user could not be asked");
                Ok(None)
            }
        }
    }

    /// Cancels what is left of it.
    async fn forget(&self, request: &Request<'_>) {
        if let Ok(Some(transfer)) = self.slskd.transfer(request.batch).await {
            let user = &request.file.username;
            if let Err(e) = self.slskd.remove(user, &transfer.id).await {
                warn!(error = %e, "could not remove a transfer");
            }
        }
    }

    /// `patience` is for their queue. Once it starts, only a stall ends it.
    async fn follow(&self, request: &Request<'_>, patience: Duration) -> Attempt {
        let asked = Instant::now();
        let mut received = 0;
        let mut last_news = asked;
        loop {
            sleep(self.patience.poll).await;
            let transfer = match self.slskd.transfer(request.batch).await {
                Ok(Some(transfer)) => transfer,
                Ok(None) => return Attempt::Failed,
                Err(e) if last_news.elapsed() > self.patience.stalled => {
                    warn!(error = %e, "lost track of a download");
                    return Attempt::Failed;
                }
                Err(_) => continue,
            };
            if transfer.succeeded() {
                return match self.arrival(&request.destination).await {
                    Some(path) => Attempt::Arrived(path),
                    None => Attempt::Failed,
                };
            }
            if transfer.ended() {
                info!(
                    state = transfer.state,
                    error = transfer.exception,
                    "a download failed"
                );
                return Attempt::Failed;
            }
            if transfer.bytes_transferred > received {
                received = transfer.bytes_transferred;
                last_news = Instant::now();
            } else if received > 0 {
                if last_news.elapsed() > self.patience.stalled {
                    return Attempt::Failed;
                }
            } else if asked.elapsed() > patience {
                return Attempt::Queued;
            }
        }
    }

    /// The only file in `destination`. It is moved there after the transfer ends.
    async fn arrival(&self, destination: &str) -> Option<PathBuf> {
        let directory = self.downloads_dir.join(destination);
        for _ in 0..20 {
            if let Ok(mut entries) = tokio::fs::read_dir(&directory).await {
                if let Ok(Some(entry)) = entries.next_entry().await {
                    return Some(entry.path());
                }
            }
            sleep(self.patience.poll).await;
        }
        warn!(?directory, "a finished download is not where it should be");
        None
    }
}
