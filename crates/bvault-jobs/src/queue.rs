//! Postgres-backed work queue.
//!
//! Claiming uses `FOR UPDATE SKIP LOCKED` so any number of workers can pull work
//! concurrently without blocking one another. Each claim takes a lease
//! (`locked_until`); **dead-worker recovery is automatic** because a claim also
//! considers `running` jobs whose lease has expired — a pod killed mid-job just
//! loses its lease and the job is re-served. Combined with content-hash-keyed,
//! idempotent artifact writes, redoing a job is always safe.
//!
//! The queue knows nothing about batches: a batch is a derived, user-facing view
//! assembled by the gateway from the artifact store (done) and the dead-letter
//! (failed). The only concession here is [`Queue::count_dead`], a generic
//! "how many of these hashes are dead" probe over a plain hash list.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::postgres::{PgPool, PgPoolOptions};
use tracing::Instrument;

use crate::model::{Job, JobKind, JobStatus};
use crate::Result;

/// Handle to the queue. Cheap to clone — wraps a connection pool.
#[derive(Clone)]
pub struct Queue {
    pool: PgPool,
}

impl Queue {
    /// Fetch a single job by id (for status polling). `None` if unknown.
    pub async fn get(&self, job_id: i64) -> Result<Option<Job>> {
        let job = sqlx::query_as::<_, Job>(
            r#"
            select id, kind, dedup_key, payload, status, attempts,
                   max_attempts, locked_until, last_error, created_at, finished_at,
                   traceparent, result
            from jobs where id = $1
            "#,
        )
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(job)
    }

    /// Give a claimed job back, to be claimed again no sooner than `after` from now:
    /// what it needs isn't there yet. `why` is kept as its last error meanwhile.
    pub async fn postpone(&self, job_id: i64, after: Duration, why: &str) -> Result<()> {
        sqlx::query(
            r#"
            update jobs
            set status = 'pending', locked_until = null, last_error = $3,
                run_after = now() + make_interval(secs => $2), updated_at = now()
            where id = $1
            "#,
        )
        .bind(job_id)
        .bind(after.as_secs() as f64)
        .bind(why)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// When a postponed job may be claimed again; None if it isn't waiting.
    pub async fn waiting_until(&self, job_ids: &[i64]) -> Result<HashMap<i64, DateTime<Utc>>> {
        let rows: Vec<(i64, DateTime<Utc>)> = sqlx::query_as(
            "select id, run_after from jobs
             where id = any($1) and status = 'pending' and run_after > now()",
        )
        .bind(job_ids)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// The jobs with these ids, by id; ids with none are left out.
    pub async fn get_many(&self, job_ids: &[i64]) -> Result<HashMap<i64, Job>> {
        let jobs = sqlx::query_as::<_, Job>(
            r#"
            select id, kind, dedup_key, payload, status, attempts,
                   max_attempts, locked_until, last_error, created_at, finished_at,
                   traceparent, result
            from jobs where id = any($1)
            "#,
        )
        .bind(job_ids)
        .fetch_all(&self.pool)
        .await?;
        Ok(jobs.into_iter().map(|job| (job.id, job)).collect())
    }

    /// Terminally park a job as `dead` — for work executed outside the worker
    /// pool (the yt-dlp service), where `fail`'s retry path doesn't apply
    /// because nothing will re-claim it.
    pub async fn mark_dead(&self, job_id: i64, error: &str) -> Result<()> {
        sqlx::query(
            r#"
            update jobs
            set status = 'dead', last_error = $2, locked_until = null,
                finished_at = now(), updated_at = now()
            where id = $1
            "#,
        )
        .bind(job_id)
        .bind(error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Connect to Postgres (DSN injected from config — never hardcoded).
    /// Migrations are the gateway's responsibility, not the queue's.
    pub async fn connect(url: &str, max_conns: u32) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(max_conns)
            .connect(url)
            .await?;
        Ok(Self { pool })
    }

    /// Build from an existing pool — for tests, or to share the gateway's pool.
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Idempotent enqueue. If an active (pending/running) job already exists for
    /// this `(kind, dedup_key)`, its id is returned and nothing new is created,
    /// so re-submitting the same hash is a no-op rather than a duplicate.
    ///
    /// The caller's trace context is captured here rather than passed in: every
    /// enqueue happens inside the request span that caused it, so the ambient
    /// context is always the right answer and no call site can forget to pass
    /// it. On conflict the *original* traceparent is kept — the work belongs to
    /// the trace that first asked for it, and it will only ever run once.
    ///
    /// The enqueue runs inside a `producer` span, which is the outgoing half of
    /// the queue's service-graph edge: Tempo pairs it with the worker's
    /// `consumer` span to draw gateway → analysis-worker and to measure how
    /// long work sits between the two. The pairing is by parent-child, so the
    /// `traceparent` written to the row is captured *inside* that span — it has
    /// to be the consumer's parent, not the request span above it.
    ///
    /// Returns the job id (new or existing).
    pub async fn enqueue<T: Serialize>(
        &self,
        kind: JobKind,
        dedup_key: &str,
        payload: &T,
        max_attempts: i32,
    ) -> Result<i64> {
        let payload = serde_json::to_value(payload)?;
        // The jobs table is the broker, so `postgresql` is the messaging system.
        let span = bvault_telemetry::producer_span("postgresql", kind.as_str());

        async move {
            // The no-op UPDATE on conflict lets RETURNING give us the existing id
            // whether we inserted a new row or collided with an active one.
            let (id,): (i64,) = sqlx::query_as(
                r#"
                insert into jobs (kind, dedup_key, payload, max_attempts, traceparent)
                values ($1, $2, $3, $4, $5)
                on conflict (kind, dedup_key) where status in ('pending', 'running')
                do update set updated_at = now()
                returning id
                "#,
            )
            .bind(kind)
            .bind(dedup_key)
            .bind(payload)
            .bind(max_attempts)
            .bind(bvault_telemetry::current_traceparent())
            .fetch_one(&self.pool)
            .await?;
            Ok(id)
        }
        .instrument(span)
        .await
    }

    /// Atomically claim the oldest runnable job of `kind`, leasing it for
    /// `lease`. Returns `None` when the queue is empty. Safe under concurrency:
    /// `SKIP LOCKED` means competing workers never block on the same row.
    pub async fn claim(&self, kind: JobKind, lease: Duration) -> Result<Option<Job>> {
        let job = sqlx::query_as::<_, Job>(
            r#"
            update jobs
            set status = 'running',
                attempts = attempts + 1,
                locked_at = now(),
                locked_until = now() + make_interval(secs => $2),
                updated_at = now()
            where id = (
                select id from jobs
                where kind = $1
                  and (status = 'pending' or status = 'failed'
                       or (status = 'running' and locked_until < now()))
                  and (run_after is null or run_after <= now())
                order by created_at
                for update skip locked
                limit 1
            )
            returning id, kind, dedup_key, payload, status, attempts,
                      max_attempts, locked_until, last_error, created_at, finished_at,
                   traceparent, result
            "#,
        )
        .bind(kind)
        .bind(lease.as_secs() as i64)
        .fetch_optional(&self.pool)
        .await?;
        Ok(job)
    }

    /// Extend a running job's lease. Call periodically during long analyses so
    /// the job isn't reclaimed as dead while it's still being worked.
    pub async fn heartbeat(&self, job_id: i64, lease: Duration) -> Result<()> {
        sqlx::query(
            r#"
            update jobs
            set locked_until = now() + make_interval(secs => $2), updated_at = now()
            where id = $1 and status = 'running'
            "#,
        )
        .bind(job_id)
        .bind(lease.as_secs() as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// [`Queue::heartbeat`], leaving what there is so far for clients to see.
    pub async fn progress(
        &self,
        job_id: i64,
        so_far: &serde_json::Value,
        lease: Duration,
    ) -> Result<()> {
        sqlx::query(
            r#"
            update jobs
            set result = $2, locked_until = now() + make_interval(secs => $3),
                updated_at = now()
            where id = $1 and status = 'running'
            "#,
        )
        .bind(job_id)
        .bind(so_far)
        .bind(lease.as_secs() as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Mark a job succeeded. Idempotent artifact writes make re-completing a
    /// reclaimed job harmless.
    pub async fn complete(&self, job_id: i64) -> Result<()> {
        sqlx::query(
            r#"
            update jobs
            set status = 'succeeded', locked_until = null,
                finished_at = now(), updated_at = now()
            where id = $1
            "#,
        )
        .bind(job_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// [`Queue::complete`], keeping what the job produced so clients can find it.
    pub async fn complete_with(&self, job_id: i64, result: &serde_json::Value) -> Result<()> {
        sqlx::query(
            r#"
            update jobs
            set status = 'succeeded', result = $2, locked_until = null,
                finished_at = now(), updated_at = now()
            where id = $1
            "#,
        )
        .bind(job_id)
        .bind(result)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record a failure. Retryable (back to `pending`) until `attempts` reaches
    /// `max_attempts`, then parked as `dead` for inspection rather than looping.
    /// `attempts` was already incremented at claim time.
    pub async fn fail(&self, job_id: i64, error: &str) -> Result<()> {
        sqlx::query(
            r#"
            update jobs
            -- The cast matters: a CASE of literals is text, which Postgres won't
            -- assign to an enum column, and then no job would ever fail.
            set status = (case when attempts >= max_attempts then 'dead' else 'failed' end)::job_status,
                last_error = $2,
                locked_until = null,
                finished_at = case when attempts >= max_attempts then now() else null end,
                updated_at = now()
            where id = $1
            "#,
        )
        .bind(job_id)
        .bind(error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Count jobs by status for a kind — a coarse queue-health probe. (Batch
    /// progress is computed by the gateway from the store, not from here.)
    pub async fn counts(&self, kind: JobKind) -> Result<Vec<(JobStatus, i64)>> {
        let rows = sqlx::query_as::<_, (JobStatus, i64)>(
            "select status, count(*) from jobs where kind = $1 group by status",
        )
        .bind(kind)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Of the given dedup keys (hashes), how many are parked as `dead`. Lets the
    /// gateway count permanently-failed tracks toward a batch's completion so a
    /// dead track doesn't hang the progress bar forever.
    pub async fn count_dead(&self, kind: JobKind, dedup_keys: &[String]) -> Result<i64> {
        let (n,): (i64,) = sqlx::query_as(
            r#"
            select count(*) from jobs
            where kind = $1 and status = 'dead' and dedup_key = any($2)
            "#,
        )
        .bind(kind)
        .bind(dedup_keys)
        .fetch_one(&self.pool)
        .await?;
        Ok(n)
    }

    /// Status of the most recent job for each of the given dedup keys. Keys that
    /// never had a job are absent from the map. One query for a whole page of
    /// tracks, so a listing never asks per row.
    pub async fn latest_statuses(
        &self,
        kind: JobKind,
        dedup_keys: &[String],
    ) -> Result<HashMap<String, JobStatus>> {
        let rows = sqlx::query_as::<_, (String, JobStatus)>(
            r#"
            select distinct on (dedup_key) dedup_key, status
            from jobs
            where kind = $1 and dedup_key = any($2)
            order by dedup_key, id desc
            "#,
        )
        .bind(kind)
        .bind(dedup_keys)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// The most recent job for each of the given dedup keys that ever had one.
    pub async fn latest(
        &self,
        kind: JobKind,
        dedup_keys: &[String],
    ) -> Result<HashMap<String, Job>> {
        let jobs = sqlx::query_as::<_, Job>(
            r#"
            select distinct on (dedup_key)
                   id, kind, dedup_key, payload, status, attempts, max_attempts,
                   locked_until, last_error, created_at, finished_at, traceparent, result
            from jobs
            where kind = $1 and dedup_key = any($2)
            order by dedup_key, id desc
            "#,
        )
        .bind(kind)
        .bind(dedup_keys)
        .fetch_all(&self.pool)
        .await?;
        Ok(jobs
            .into_iter()
            .map(|job| (job.dedup_key.clone(), job))
            .collect())
    }

    /// The jobs of `kinds` a user asked for (by the payload's `user_id`), unfinished
    /// ones first and then the most recently finished. Only the latest job per
    /// dedup key: a retry replaces the attempt it repeats.
    pub async fn recent_of_user(
        &self,
        kinds: &[JobKind],
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<Job>> {
        Ok(sqlx::query_as::<_, Job>(
            r#"
            select * from (
                select distinct on (kind, dedup_key)
                       id, kind, dedup_key, payload, status, attempts, max_attempts,
                       locked_until, last_error, created_at, finished_at, traceparent, result
                from jobs
                -- As text, which needs no array type for the enum.
                where kind::text = any($1) and payload ->> 'user_id' = $2
                order by kind, dedup_key, id desc
            ) latest
            order by finished_at desc nulls first, id desc
            limit $3
            "#,
        )
        .bind(kinds.iter().map(JobKind::as_str).collect::<Vec<_>>())
        .bind(user_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Dedup keys of jobs already `succeeded` for a kind, restricted to those
    /// matching `key_prefix` (a plain LIKE prefix — callers pass a value with no
    /// `%`/`_`, e.g. a UUID + ':'). Lets the CLI diff a playlist against what it
    /// has already ingested so a resumed run only submits tracks that never
    /// finished, instead of re-downloading everything (job dedup is in-flight
    /// only, so terminal jobs don't otherwise suppress a re-submit).
    pub async fn completed_keys(&self, kind: JobKind, key_prefix: &str) -> Result<Vec<String>> {
        let pattern = format!("{key_prefix}%");
        let rows: Vec<(String,)> = sqlx::query_as(
            r#"
            select dedup_key from jobs
            where kind = $1 and status = 'succeeded' and dedup_key like $2
            "#,
        )
        .bind(kind)
        .bind(pattern)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(k,)| k).collect())
    }
}
