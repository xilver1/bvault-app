//! The language model, behind an OpenAI-compatible API: LiteLLM, which holds the real
//! provider's key and stops at the budget.

use std::time::Duration;

use anyhow::Context;
use serde_json::{json, Value};

use crate::config::LlmConfig;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the budget is spent")]
    Budget,
    #[error("the model answered {0}: {1}")]
    Refused(u16, String),
    #[error("the model can't be reached: {0}")]
    Unreachable(#[from] reqwest::Error),
    #[error("the model's answer makes no sense: {0}")]
    Nonsense(&'static str),
}

pub struct Llm {
    http: reqwest::Client,
    config: LlmConfig,
}

pub struct Answer {
    /// The assistant's message, to go back with the next request.
    pub message: Value,
    /// In the currency the gateway counts in.
    pub cost: f64,
}

impl Llm {
    pub fn new(config: LlmConfig) -> anyhow::Result<Self> {
        let mut http = reqwest::Client::builder().timeout(Duration::from_secs(120));
        if let Some(path) = &config.ca_file {
            let pem = std::fs::read(path).with_context(|| format!("reading {path:?}"))?;
            http = http.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
        }
        Ok(Self {
            http: http.build()?,
            config,
        })
    }

    pub fn model(&self) -> &str {
        &self.config.model
    }

    /// `must_call` is the tool the model has to use, or null to let it choose.
    pub async fn chat(
        &self,
        messages: &[Value],
        tools: &Value,
        must_call: Option<&str>,
    ) -> Result<Answer, Error> {
        let choice = match must_call {
            Some(name) => json!({"type": "function", "function": {"name": name}}),
            None => json!("auto"),
        };
        let mut request = json!({
            "model": self.config.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": choice,
            "temperature": 0.2,
            "max_tokens": 16_000, // sixty tracks are half of that
        });
        if let Some(effort) = &self.config.reasoning_effort {
            request["reasoning_effort"] = json!(effort);
        }
        let response = self
            .http
            .post(format!("{}/chat/completions", self.config.base_url))
            .bearer_auth(&self.config.api_key)
            .json(&request)
            .send()
            .await?;

        let status = response.status();
        let cost = response
            .headers()
            .get("x-litellm-response-cost")
            .and_then(|value| value.to_str().ok()?.parse().ok())
            .unwrap_or(0.0);
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            if text.to_lowercase().contains("budget") {
                return Err(Error::Budget);
            }
            let start: String = text.chars().take(300).collect();
            return Err(Error::Refused(status.as_u16(), start));
        }
        let mut body: Value = response.json().await?;
        let mut message = body["choices"][0]["message"].take();
        let Some(fields) = message.as_object_mut() else {
            return Err(Error::Nonsense("no message"));
        };
        // Repeats the reasoning, and would be paid for again with each request.
        fields.remove("provider_specific_fields");
        fields.entry("content").or_insert(Value::Null);
        Ok(Answer { message, cost })
    }
}
