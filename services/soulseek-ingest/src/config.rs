//! 12-factor config from the environment. No config file, no hardcoded paths.

use std::path::PathBuf;

use anyhow::{anyhow, Result};

#[derive(Debug, Clone)]
pub struct Config {
    /// Postgres DSN for the job queue.
    pub database_url: String,
    pub gateway_url: String,
    pub internal_api_key: String,
    pub slskd_url: String,
    pub slskd_api_key: String,
    /// Where slskd leaves what it downloads: a directory shared with it.
    pub downloads_dir: PathBuf,
    /// Null to do without a model: searches by words still work.
    pub llm: Option<LlmConfig>,
    /// yt-dlp-ingest, whose YouTube search tells the model what songs are called.
    pub yt_dlp_service_url: Option<String>,
    pub bind_addr: String,
}

#[derive(Debug, Clone)]
pub struct LlmConfig {
    /// An OpenAI-compatible API, up to and including `/v1`.
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// How much it thinks before answering, as `none` or `low`. Null for its own way.
    pub reasoning_effort: Option<String>,
    /// PEM file with the CA of a gateway that has its own.
    pub ca_file: Option<PathBuf>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            database_url: required("DATABASE_URL")?,
            gateway_url: required("GATEWAY_URL")?,
            internal_api_key: required("INTERNAL_API_KEY")?,
            slskd_url: optional("SLSKD_URL", "http://127.0.0.1:5030"),
            slskd_api_key: required("SLSKD_API_KEY")?,
            downloads_dir: optional("DOWNLOADS_DIR", "/downloads").into(),
            llm: LlmConfig::from_env()?,
            yt_dlp_service_url: present("YT_DLP_SERVICE_URL"),
            bind_addr: optional("BIND_ADDR", "0.0.0.0:8080"),
        })
    }
}

impl LlmConfig {
    pub fn from_env() -> Result<Option<Self>> {
        let Some(base_url) = present("LLM_BASE_URL") else {
            return Ok(None);
        };
        Ok(Some(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: required("LLM_API_KEY")?,
            model: required("LLM_MODEL")?,
            reasoning_effort: present("LLM_REASONING_EFFORT"),
            ca_file: present("LLM_CA_FILE").map(PathBuf::from),
        }))
    }
}

fn required(key: &str) -> Result<String> {
    present(key).ok_or_else(|| anyhow!("missing required env var {key}"))
}

pub fn present(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

fn optional(key: &str, default: &str) -> String {
    present(key).unwrap_or_else(|| default.to_string())
}
