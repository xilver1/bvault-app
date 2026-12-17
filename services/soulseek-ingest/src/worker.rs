//! Claims what the gateway queued and sees each job through.

use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::time::sleep;
use tracing::{error, field::Empty, info, info_span, warn, Instrument, Span};

use bvault_jobs::{
    Job, JobKind, Queue, SearchMode, SearchStep, SoulseekDownloadJob, SoulseekSearchJob,
    SoulseekSearchResult,
};

use crate::agent::{Progress, Searcher};
use crate::download::{Downloader, Failure, Patience};
use crate::gateway::Gateway;

const LEASE: Duration = Duration::from_secs(300);
const HEARTBEAT: Duration = Duration::from_secs(60);
/// Someone is looking at the screen while a search waits.
const IDLE: Duration = Duration::from_secs(1);
const SEARCHES_AT_ONCE: usize = 2;
/// Most of them do nothing but wait in someone's queue. The disk is the limit: each
/// file can be of 200 MB.
const DOWNLOADS_AT_ONCE: usize = 16;
/// A file nobody sent is asked for again this often…
const TRY_AGAIN: Duration = Duration::from_secs(30 * 60);
/// …for this many days from when it was chosen.
const WAIT_DAYS: i64 = 7;

pub struct Worker {
    pub queue: Queue,
    pub gateway: Gateway,
    pub searcher: Searcher,
    pub downloads_dir: PathBuf,
}

/// Writes the steps where the gateway reads them, which also keeps the job ours.
struct JobProgress<'a> {
    queue: &'a Queue,
    job_id: i64,
}

impl Progress for JobProgress<'_> {
    async fn steps(&self, steps: &[SearchStep]) {
        let so_far = SoulseekSearchResult {
            steps: steps.to_vec(),
            ..Default::default()
        };
        let Ok(so_far) = serde_json::to_value(so_far) else {
            return;
        };
        if let Err(e) = self.queue.progress(self.job_id, &so_far, LEASE).await {
            warn!(error = %e, "could not tell how the search is going");
        }
    }
}

impl Worker {
    pub async fn run(&self) {
        tokio::join!(
            self.serve(JobKind::SoulseekSearch, SEARCHES_AT_ONCE),
            self.serve(JobKind::SoulseekDownload, DOWNLOADS_AT_ONCE),
        );
    }

    async fn serve(&self, kind: JobKind, at_once: usize) {
        let mut under_way = FuturesUnordered::new();
        loop {
            let mut pause = IDLE;
            if under_way.len() < at_once {
                match self.queue.claim(kind, LEASE).await {
                    Ok(Some(job)) => {
                        under_way.push(self.process(job));
                        continue;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        error!(error = %e, "claim failed; backing off");
                        pause = Duration::from_secs(5);
                    }
                }
            }
            let claim_again = sleep(pause);
            tokio::pin!(claim_again);
            // What is under way only moves while it is waited for.
            tokio::select! {
                Some(()) = under_way.next() => {}
                () = claim_again => {}
            }
        }
    }

    async fn process(&self, job: Job) {
        // Mirrors the producer side in Queue::enqueue, for Tempo to pair them.
        let span = info_span!(
            "soulseek-job",
            otel.kind = "consumer",
            otel.status_code = Empty,
            messaging.system = "postgresql",
            messaging.operation.name = "process",
            messaging.destination.name = job.kind.as_str(),
            job.id = job.id,
        );
        bvault_telemetry::set_parent(&span, job.traceparent.as_deref());
        async {
            let work = async {
                if job.kind == JobKind::SoulseekSearch {
                    self.search(&job).await
                } else {
                    self.download(&job).await
                }
            };
            let outcome = tokio::select! {
                outcome = work => outcome,
                never = self.keep(job.id) => never,
            };
            if let Err(e) = outcome {
                Span::current().record("otel.status_code", "ERROR");
                warn!(job = job.id, error = %e, "job failed");
                if let Err(e) = self.queue.mark_dead(job.id, &e.to_string()).await {
                    error!(job = job.id, error = %e, "could not record the job's failure");
                }
            }
        }
        .instrument(span)
        .await
    }

    /// Renews the lease for as long as it is polled.
    async fn keep<T>(&self, job_id: i64) -> T {
        loop {
            sleep(HEARTBEAT).await;
            if let Err(e) = self.queue.heartbeat(job_id, LEASE).await {
                warn!(job = job_id, error = %e, "could not renew the lease");
            }
        }
    }

    async fn search(&self, job: &Job) -> anyhow::Result<()> {
        let asked: SoulseekSearchJob = job.payload_as()?;
        let progress = JobProgress {
            queue: &self.queue,
            job_id: job.id,
        };
        let result = match asked.mode {
            SearchMode::Ai => self.searcher.by_request(&asked.prompt, &progress).await?,
            SearchMode::Words => self.searcher.by_words(&asked.prompt, &progress).await?,
        };
        let tracks = result.tracks.len();
        let result = serde_json::to_value(result)?;
        self.queue.complete_with(job.id, &result).await?;
        info!(job = job.id, tracks, "searched");
        Ok(())
    }

    async fn download(&self, job: &Job) -> anyhow::Result<()> {
        let asked: SoulseekDownloadJob = job.payload_as()?;
        let folder = format!("job-{}", job.id);
        let directory = self.downloads_dir.join(&folder);
        // Left by a worker that died with this same job.
        let _ = tokio::fs::remove_dir_all(&directory).await;

        let downloader = Downloader {
            slskd: &self.searcher.slskd,
            downloads_dir: &self.downloads_dir,
            patience: Patience::default(),
        };
        let outcome = async {
            let file = downloader.get(&asked.track, &folder).await?;
            let uploading =
                self.gateway
                    .upload(&asked.user_id, &asked.track, asked.named.as_ref(), &file);
            let hash = uploading.await?;
            let reporting = self.gateway.report(&asked.user_id, job.id, &hash);
            reporting.await
        }
        .await;
        let _ = tokio::fs::remove_dir_all(&directory).await;
        if let Err(e) = &outcome {
            // Nobody sent it, or the server isn't on Soulseek: someone may be later.
            let waits = matches!(
                e.downcast_ref::<Failure>(),
                Some(Failure::NoSource(_) | Failure::Offline)
            );
            if waits && Utc::now() - job.created_at < chrono::Duration::days(WAIT_DAYS) {
                self.queue
                    .postpone(job.id, TRY_AGAIN, &format!("waiting: {e}"))
                    .await?;
                info!(job = job.id, "nobody sent it; trying again later");
                return Ok(());
            }
        }
        outcome?;
        info!(job = job.id, "downloaded");
        Ok(())
    }
}
