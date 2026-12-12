//! The claim → analyze → store loop.
//!
//! One job at a time; scale out by running more replicas (the k8s-native model),
//! not by threading inside a single worker. Analysis is CPU-bound and blocking,
//! so it runs on a blocking thread while only the queue calls stay async.
//!
//! Correctness leans entirely on the substrate: claims auto-reclaim dead leases,
//! enqueue is idempotent, and artifact writes are content-addressed and
//! idempotent — so a reclaimed or duplicated job simply redoes deterministic
//! work and writes the same bytes. Nothing here needs its own locking.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tracing::{error, field::Empty, info, Instrument, Span};

use bvault_analysis::AnalyzeOptions;
use bvault_jobs::{AnalysisJob, Job, JobKind, Queue};
use bvault_store::{ArtifactStore, RawStore};

use crate::health::Health;

/// Shared, read-only handles for every job.
pub struct Worker {
    pub queue: Queue,
    pub raw: RawStore,
    pub artifacts: ArtifactStore,
    pub opts: AnalyzeOptions,
}

impl Worker {
    /// Run forever: claim, process, repeat; sleep when idle. Only returns on an
    /// unrecoverable error (which restarts the pod).
    pub async fn run(
        self: Arc<Self>,
        lease: Duration,
        poll: Duration,
        health: Health,
    ) -> Result<()> {
        info!("analysis worker ready");
        loop {
            match self.queue.claim(JobKind::Analysis, lease).await {
                Ok(Some(job)) => {
                    health.tick(true);
                    health.job_started();
                    self.clone().process(job).await;
                    health.job_finished();
                }
                Ok(None) => {
                    health.tick(true);
                    tokio::time::sleep(poll).await;
                }
                Err(e) => {
                    // Transient DB hiccup — back off and retry, don't crash.
                    // Not-ready, but still live: a restart wouldn't fix the DB.
                    health.tick(false);
                    error!(error = %e, "claim failed; backing off");
                    tokio::time::sleep(poll).await;
                }
            }
        }
    }

    /// Drive one job to a terminal state.
    ///
    /// The whole job runs inside one span, re-parented onto the `traceparent`
    /// the gateway stored on the row. That is what closes the loop in Tempo:
    /// the "analyze these playlists" request and the analysis that happens
    /// minutes later in a different pod are one trace, not two. A row with no
    /// traceparent (enqueued before this shipped, or with tracing off) just
    /// starts its own.
    async fn process(self: Arc<Self>, job: Job) {
        // The incoming half of the queue's service-graph edge. The messaging
        // attributes must mirror the producer side in `Queue::enqueue`, since
        // Tempo pairs producer↔consumer to draw gateway → analysis-worker.
        let span = tracing::info_span!(
            "analysis-job",
            otel.kind = "consumer",
            otel.status_code = Empty,
            messaging.system = "postgresql",
            messaging.operation.name = "process",
            messaging.destination.name = JobKind::Analysis.as_str(),
            job.id = job.id,
            job.attempt = job.attempts,
            track.hash = %job.dedup_key,
        );
        bvault_telemetry::set_parent(&span, job.traceparent.as_deref());

        async move {
            let job_id = job.id;
            let payload: AnalysisJob = match job.payload_as() {
                Ok(p) => p,
                Err(e) => {
                    // A malformed payload can never succeed; fail it (it dead-letters
                    // after max_attempts) rather than spin.
                    Span::current().record("otel.status_code", "ERROR");
                    self.fail(job_id, &format!("bad payload: {e}")).await;
                    return;
                }
            };

            let hash = payload.hash.clone();
            let worker = self.clone();
            // Created here so it is a child of the job span, then entered on the
            // blocking thread — otherwise the decode/analyse work, which is
            // where all the time actually goes, would show up as a gap.
            let work_span = tracing::info_span!("analyze-track", %hash);
            // CPU-bound + blocking I/O → off the async runtime.
            let outcome = tokio::task::spawn_blocking(move || {
                let _entered = work_span.enter();
                worker.analyze(&payload)
            })
            .await;

            match outcome {
                Ok(Ok(())) => {
                    info!(job = job_id, %hash, "analyzed");
                    let _ = self.queue.complete(job_id).await;
                }
                Ok(Err(e)) => {
                    Span::current().record("otel.status_code", "ERROR");
                    error!(job = job_id, %hash, error = %e, "analysis failed");
                    self.fail(job_id, &e.to_string()).await;
                }
                Err(join) => {
                    Span::current().record("otel.status_code", "ERROR");
                    error!(job = job_id, %hash, error = %join, "analysis task panicked");
                    self.fail(job_id, &format!("panicked: {join}")).await;
                }
            }
        }
        .instrument(span)
        .await
    }

    /// Record a failure. If even that fails the lease runs out and the job is
    /// served again, which looks like an endless retry — so leave a trace of it.
    async fn fail(&self, job_id: i64, reason: &str) {
        if let Err(e) = self.queue.fail(job_id, reason).await {
            error!(job = job_id, error = %e, "could not record the job's failure");
        }
    }

    /// The actual work — fully synchronous, runs on a blocking thread.
    fn analyze(&self, payload: &AnalysisJob) -> Result<()> {
        // A reclaimed or duplicate job whose output already exists is a no-op.
        // Unless a better analyzer has come since: then it is done again.
        if let Some(revision) = self.artifacts.revision(&payload.hash) {
            let bytes = self.artifacts.get(&payload.hash, "analysis.json")?;
            let made: Analyzed = serde_json::from_slice(&bytes).context("reading analysis")?;
            if bvault_analysis::is_current(revision, made.duration_secs, made.sample_rate) {
                return Ok(());
            }
        }

        // The hex hash is identity; parse it back to the u64 the analyzer records
        // (the same value ingestion computed with core's hasher).
        let file_hash = u64::from_str_radix(&payload.hash, 16)
            .with_context(|| format!("hash is not hex: {}", payload.hash))?;

        let file = self.raw.open(&payload.raw_location)?;
        let file_size = file.metadata()?.len();
        let hint_ext = Path::new(&payload.raw_location)
            .extension()
            .and_then(|e| e.to_str());

        let analysis = bvault_analysis::analyze_source(
            Box::new(file),
            hint_ext,
            file_size,
            file_hash,
            payload.fallback_title.as_deref(),
            &self.opts,
        )?;

        // Persist the small, regenerate the large: the durable artifact is the
        // analysis result itself. ANLZ, the .pdb, and Contents are rendered from
        // it at export time — they depend on the export layout (e.g. the
        // /Contents path baked into ANLZ's PPTH tag), so they're not produced
        // here.
        let json = serde_json::to_vec(&analysis).context("serializing analysis")?;
        self.artifacts.put(
            &payload.hash,
            bvault_analysis::REVISION,
            &[("analysis.json", &json)],
        )?;
        Ok(())
    }
}

/// The part of a stored analysis that tells whether it is still good.
#[derive(serde::Deserialize)]
struct Analyzed {
    duration_secs: f64,
    sample_rate: u32,
}
