use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{PageVmError, Result};

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub temperature: f32,
    pub timeout_secs: u64,
}

impl LlmConfig {
    pub fn from_env() -> Self {
        let api_key = std::env::var("PAGEVM_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .unwrap_or_default();
        let base_url = std::env::var("PAGEVM_BASE_URL")
            .or_else(|_| std::env::var("OPENAI_BASE_URL"))
            .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
        let model = std::env::var("PAGEVM_MODEL")
            .or_else(|_| std::env::var("OPENAI_MODEL"))
            .unwrap_or_else(|_| "gpt-4o-mini".to_string());
        Self {
            api_key,
            base_url,
            model,
            temperature: 0.1,
            timeout_secs: 90,
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.api_key.is_empty()
            || self.base_url.contains("localhost")
            || self.base_url.contains("127.0.0.1")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct ChatCompletion {
    pub content: String,
    pub usage: TokenUsage,
}

/// Minimal zero-async OpenAI-compatible Chat Completions client.
/// Works with OpenAI, DeepSeek, Gemini OpenAI endpoint, Anthropic-compatible gateways, Ollama, vLLM, and LM Studio.
pub struct LlmClient {
    config: LlmConfig,
    agent: ureq::Agent,
}

impl LlmClient {
    pub fn new(config: LlmConfig) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build();
        Self { config, agent }
    }

    pub fn config(&self) -> &LlmConfig {
        &self.config
    }

    pub fn chat(&self, messages: &[ChatMessage], json_mode: bool) -> Result<ChatCompletion> {
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let mut body = json!({
            "model": self.config.model,
            "messages": messages,
            "temperature": self.config.temperature,
        });
        if json_mode {
            body["response_format"] = json!({ "type": "json_object" });
        }

        let mut req = self
            .agent
            .post(&url)
            .set("Content-Type", "application/json");
        if !self.config.api_key.is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", self.config.api_key));
        }

        let resp = match req.send_json(body) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                return Err(PageVmError::Llm(format!("HTTP {code} from {url}: {text}")));
            }
            Err(ureq::Error::Transport(t)) => {
                return Err(PageVmError::Llm(format!(
                    "transport error calling {url}: {t}"
                )));
            }
        };

        let val: Value = resp
            .into_json()
            .map_err(|e| PageVmError::Llm(format!("invalid JSON response: {e}")))?;

        let content = val["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| {
                PageVmError::Llm(format!("missing assistant content in response: {val}"))
            })?
            .to_string();

        let usage = TokenUsage {
            prompt_tokens: val["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            completion_tokens: val["usage"]["completion_tokens"].as_u64().unwrap_or(0),
            total_tokens: val["usage"]["total_tokens"].as_u64().unwrap_or(0),
        };

        Ok(ChatCompletion { content, usage })
    }
}
