//! soulseek-ingest: finds music on Soulseek from what a user says, and brings the
//! tracks they choose to their library. slskd, next to it, is who speaks to the network.

mod agent;
mod catalogue;
mod config;
mod download;
mod evaluate;
mod fake;
mod gateway;
mod llm;
mod lookup;
mod quality;
mod slskd;
#[cfg(test)]
mod tests;
mod worker;

use std::path::PathBuf;

use anyhow::Context;
use axum::routing::get;
use axum::Router;
use clap::{Parser, Subcommand};
use tokio::net::TcpListener;
use tracing::info;

use bvault_jobs::Queue;

use crate::agent::Searcher;
use crate::config::Config;
use crate::gateway::Gateway;
use crate::llm::Llm;
use crate::lookup::Lookup;
use crate::slskd::Slskd;
use crate::worker::Worker;

#[derive(Parser)]
struct Cli {
    /// Without one, serves the queue.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Put requests with a known answer to the model, and count its mistakes.
    Evaluate {
        /// JSON with what is shared and what is asked.
        cases: PathBuf,
        /// Only the requests that contain this text.
        #[arg(long)]
        only: Option<String>,
        /// Show everything the model said and saw.
        #[arg(long)]
        verbose: bool,
    },
    /// Stand in for slskd, to develop with neither an account nor anyone's files.
    Simulate {
        /// JSON with what is shared.
        cases: PathBuf,
        #[arg(long, default_value = "127.0.0.1:5030")]
        address: String,
        #[arg(long)]
        downloads_dir: PathBuf,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Some(Command::Evaluate {
            cases,
            only,
            verbose,
        }) => evaluate::run(&cases, only.as_deref(), verbose).await,
        Some(Command::Simulate {
            cases,
            address,
            downloads_dir,
        }) => evaluate::simulate(&cases, &address, &downloads_dir).await,
        None => serve().await,
    }
}

async fn serve() -> anyhow::Result<()> {
    // Held for the life of the process, to flush the last spans on the way out.
    let _telemetry = bvault_telemetry::init("bvault-soulseek-ingest");
    let config = Config::from_env().context("loading config from environment")?;

    let listener = TcpListener::bind(&config.bind_addr)
        .await
        .with_context(|| format!("binding {}", config.bind_addr))?;
    let router = Router::new().route("/health", get(|| async { "ok" }));
    tokio::spawn(async move { axum::serve(listener, router).await });

    let worker = Worker {
        queue: Queue::connect(&config.database_url, 4)
            .await
            .context("connecting to Postgres")?,
        gateway: Gateway::new(&config.gateway_url, &config.internal_api_key),
        searcher: Searcher {
            slskd: Slskd::new(&config.slskd_url, &config.slskd_api_key),
            llm: config.llm.map(Llm::new).transpose()?,
            lookup: config
                .yt_dlp_service_url
                .map(|url| Lookup::new(&url, &config.internal_api_key)),
        },
        downloads_dir: config.downloads_dir,
    };
    info!(
        model = worker.searcher.llm.as_ref().map(|llm| llm.model()),
        "soulseek-ingest ready"
    );
    worker.run().await;
    Ok(())
}
