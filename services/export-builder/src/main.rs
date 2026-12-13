//! bvault-export export-builder: renders a USB export into staging and serves
//! the stateless reconcile transfer. Builds are throwaway; the client (phone)
//! drives the diff-and-pull loop.

mod builds;
mod config;
mod error;
mod routes;
mod staging;
mod state;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use sqlx::postgres::PgPoolOptions;
use tokio::net::TcpListener;
use tracing::{info, warn};

use bvault_meta::Meta;
use bvault_store::{ArtifactStore, RawStore};

use crate::config::Config;
use crate::state::AppState;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    // Held for the life of the process so the batch exporter is flushed on the
    // way out instead of dropping the last spans.
    let _telemetry = bvault_telemetry::init("bvault-export-builder");

    let config = Config::from_env().context("loading config from environment")?;
    tokio::fs::create_dir_all(&config.staging_root)
        .await
        .context("creating staging root")?;

    // Read-only pool for resolving playlists; migrations are the gateway's job.
    let pool = PgPoolOptions::new()
        .max_connections(config.db_max_connections)
        .connect(&config.database_url)
        .await
        .context("connecting to Postgres")?;

    let state = AppState {
        meta: Meta::new(pool),
        artifacts: ArtifactStore::new(&config.artifact_store_root),
        raw: RawStore::new(&config.raw_store_root),
        config: Arc::new(config),
        builds: Default::default(),
    };

    // Sweep abandoned exports so staging doesn't grow without bound.
    tokio::spawn(run_sweeper(state.clone()));

    let listener = TcpListener::bind(&state.config.bind_addr)
        .await
        .with_context(|| format!("binding {}", state.config.bind_addr))?;
    info!(addr = %state.config.bind_addr, "export-builder listening");

    axum::serve(listener, routes::build_router(state)).await?;
    Ok(())
}

/// Hourly sweep of exports unused for longer than the configured TTL.
async fn run_sweeper(state: AppState) {
    let mut tick = tokio::time::interval(Duration::from_secs(3600));
    loop {
        tick.tick().await;
        let config = &state.config;
        if let Err(e) = staging::sweep(&config.staging_root, config.export_ttl).await {
            warn!(error = %e, "export sweep failed");
        }
    }
}
