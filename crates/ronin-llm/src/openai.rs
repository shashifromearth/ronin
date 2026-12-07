//! `OpenAiLlm`: the Chat Completions and Embeddings APIs, from OpenAI or any server that speaks
//! them (vLLM, LM Studio, Ollama's `/v1`, a gateway).
//!
//! * **Every call has a price.** Budgets are in dollars, so a model with no configured price is
//!   refused before the request is sent, unless `allow_unpriced` says the endpoint is free (a
//!   local server). Prices are configuration, never guessed: they change.
//! * Prompts arrive already redacted by `RunContext`; errors leave redacted by the HTTP client.
//! * Retries (429, 5xx, timeouts) are bounded by [`HttpConfig`]; the circuit breaker and budget
//!   live in `RunContext`.
//! * Embedding vectors are checked against `embedding_dimensions`: a silent size change would
//!   corrupt the vector store.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ronin_core::secret::Secret;
use ronin_core::traits::llm::{
    ChatMessage, ChatRequest, ChatResponse, FinishReason, LlmKind, LlmProvider, ModelPricing, ResponseFormat, Role,
    TokenUsage, ToolCall,
};
use ronin_core::{Result, RoninError};
use ronin_http::{Auth, HttpClient, HttpConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Which field carries the output limit. OpenAI's current models want `max_completion_tokens`;
/// many compatible servers only know `max_tokens`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    #[default]
    MaxCompletionTokens,
    MaxTokens,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenAiConfig {
    /// `https://api.openai.com/v1`, or a compatible server's base (`http://localhost:11434/v1`).
    pub base_url: String,
    /// The chat model used when a request names none. Required.
    pub model: String,
    pub embedding_model: String,
    pub embedding_dimensions: usize,
    /// Send `dimensions` with embedding requests (models that can shorten their vectors).
    pub send_dimensions: bool,
    /// Texts per embeddings request.
    pub embed_batch: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub max_tokens_field: MaxTokensField,
    /// Reasoning models reject `temperature`; set false to leave it out.
    pub supports_temperature: bool,
    /// Price per model, matched exactly, then by the longest prefix (`gpt-x` prices
    /// `gpt-x-2026-01-01`).
    pub pricing: BTreeMap<String, ModelPricing>,
    /// Treat models without a price as free instead of refusing them. For local servers only.
    pub allow_unpriced: bool,
    pub http: HttpConfig,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".into(),
            model: String::new(),
            embedding_model: "text-embedding-3-small".into(),
            embedding_dimensions: 1536,
            send_dimensions: false,
            embed_batch: 256,
            organization: None,
            project: None,
            max_tokens_field: MaxTokensField::default(),
            supports_temperature: true,
            pricing: BTreeMap::new(),
            allow_unpriced: false,
            // Long generations take minutes, not the 30s a tracker call gets.
            http: HttpConfig {
                timeout_secs: 300,
                ..HttpConfig::default()
            },
        }
    }
}

pub struct OpenAiLlm {
    api: HttpClient,
    config: OpenAiConfig,
}

/// How long a model on this computer may take for one answer, when `[llm.openai.http]` is not
/// set: a 7B model on a laptop CPU can need well over the 300 s a hosted API gets.
pub const LOCAL_TIMEOUT_SECS: u64 = 1800;

/// Is `base_url` a server on this computer (Ollama, LM Studio, llama.cpp…)?
pub fn is_local_server(base_url: &str) -> bool {
    let rest = base_url.split_once("://").map_or(base_url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = if let Some(bracketed) = host.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        host.split(':').next().unwrap_or_default()
    };
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// A local server whose `[llm.openai.http]` was left at the hosted-API default gets a long
/// timeout and no retries: a retry after a timeout makes the model start the whole prompt again,
/// and on a slow machine the attempts add up to the timeout times four.
fn local_http(config: &OpenAiConfig) -> HttpConfig {
    if is_local_server(&config.base_url) && config.http == OpenAiConfig::default().http {
        HttpConfig {
            timeout_secs: LOCAL_TIMEOUT_SECS,
            max_retries: 0,
            ..config.http.clone()
        }
    } else {
        config.http.clone()
    }
}

impl OpenAiLlm {
    /// `api_key` may be empty only for a server that needs none (`allow_unpriced` local setups).
    pub fn new(config: OpenAiConfig, api_key: Option<Secret>) -> Result<Self> {
        if config.model.trim().is_empty() {
            return Err(RoninError::Config("openai: set `model`".into()));
        }
        if config.embedding_dimensions == 0 || config.embed_batch == 0 {
            return Err(RoninError::Config(
                "openai: embedding_dimensions and embed_batch must be positive".into(),
            ));
        }
        let auth = match api_key {
            Some(key) if !key.is_empty() => Auth::Bearer(key),
            _ if config.base_url.contains("api.openai.com") => {
                return Err(RoninError::Config(
                    "openai: an API key is required for api.openai.com".into(),
                ));
            }
            _ => Auth::None,
        };
        let mut headers: Vec<(&'static str, &str)> = Vec::new();
        if let Some(org) = &config.organization {
            headers.push(("openai-organization", org));
        }
        if let Some(project) = &config.project {
            headers.push(("openai-project", project));
        }
        let api = HttpClient::with_headers("openai", &config.base_url, auth, local_http(&config), &headers)?;
        let llm = Self { api, config };
        llm.price(&llm.config.model)?;
        Ok(llm)
    }

    /// The configured price for `model`: exact, else the longest matching prefix.
    pub fn price(&self, model: &str) -> Result<ModelPricing> {
        if let Some(price) = self.config.pricing.get(model) {
            return Ok(*price);
        }
        let prefix = self
            .config
            .pricing
            .iter()
            .filter(|(key, _)| model.starts_with(key.as_str()))
            .max_by_key(|(key, _)| key.len());
        match prefix {
            Some((_, price)) => Ok(*price),
            None if self.config.allow_unpriced => Ok(ModelPricing::default()),
            None => Err(RoninError::Config(format!(
                "openai: no price configured for model `{model}`; add it under pricing (or set allow_unpriced for \
                 a free local server) so budgets can be enforced"
            ))),
        }
    }

    fn body(&self, request: &ChatRequest, model: &str) -> Value {
        let mut body = Map::new();
        body.insert("model".into(), json!(model));
        body.insert(
            "messages".into(),
            Value::Array(request.messages.iter().map(message).collect()),
        );
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": { "name": t.name, "description": t.description, "parameters": t.parameters }
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }
        if let (Some(t), true) = (request.temperature, self.config.supports_temperature) {
            // f32 → f64 would send 0.10000000149011612; go through the shortest decimal form.
            let t: f64 = t.to_string().parse().unwrap_or(f64::from(t));
            body.insert("temperature".into(), json!(t));
        }
        if let Some(max) = request.max_tokens {
            let field = match self.config.max_tokens_field {
                MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
                MaxTokensField::MaxTokens => "max_tokens",
            };
            body.insert(field.into(), json!(max));
        }
        match &request.response_format {
            ResponseFormat::Text => {}
            ResponseFormat::Json => {
                body.insert("response_format".into(), json!({ "type": "json_object" }));
            }
            ResponseFormat::JsonSchema { name, schema } => {
                // Not `strict`: strict mode rejects schemas with optional properties.
                body.insert(
                    "response_format".into(),
                    json!({ "type": "json_schema", "json_schema": { "name": schema_name(name), "schema": schema } }),
                );
            }
        }
        if !request.stop.is_empty() {
            body.insert("stop".into(), json!(request.stop));
        }
        Value::Object(body)
    }
}

/// OpenAI allows `[A-Za-z0-9_-]{1,64}` for schema names.
fn schema_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    if cleaned.is_empty() { "response".into() } else { cleaned }
}

fn message(m: &ChatMessage) -> Value {
    let mut out = Map::new();
    out.insert("role".into(), json!(m.role.to_string()));
    match m.role {
        Role::Tool => {
            out.insert("tool_call_id".into(), json!(m.tool_call_id.clone().unwrap_or_default()));
            out.insert("content".into(), json!(m.content));
        }
        Role::Assistant if !m.tool_calls.is_empty() => {
            let content = if m.content.is_empty() {
                Value::Null
            } else {
                json!(m.content)
            };
            out.insert("content".into(), content);
            let calls: Vec<Value> = m
                .tool_calls
                .iter()
                .map(|c| {
                    // The API wants arguments as a JSON string.
                    let arguments = match &c.arguments {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    json!({ "id": c.id, "type": "function", "function": { "name": c.name, "arguments": arguments } })
                })
                .collect();
            out.insert("tool_calls".into(), Value::Array(calls));
        }
        _ => {
            out.insert("content".into(), json!(m.content));
        }
    }
    Value::Object(out)
}

#[derive(Debug, Deserialize)]
struct Completion {
    #[serde(default)]
    model: String,
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: AssistantMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AssistantMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Vec<WireToolCall>,
}

#[derive(Debug, Deserialize)]
struct WireToolCall {
    id: String,
    function: WireFunction,
}

#[derive(Debug, Deserialize)]
struct WireFunction {
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct Embeddings {
    data: Vec<Embedding>,
}

#[derive(Debug, Deserialize)]
struct Embedding {
    index: usize,
    embedding: Vec<f32>,
}

fn finish(reason: Option<&str>) -> FinishReason {
    match reason {
        Some("stop") | None => FinishReason::Stop,
        Some("length") => FinishReason::Length,
        Some("tool_calls" | "function_call") => FinishReason::ToolCalls,
        Some("content_filter") => FinishReason::ContentFilter,
        Some(_) => FinishReason::Other,
    }
}

#[async_trait]
impl LlmProvider for OpenAiLlm {
    fn kind(&self) -> LlmKind {
        LlmKind::OpenAi
    }

    fn default_model(&self) -> &str {
        &self.config.model
    }

    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        let model = request.model.clone().unwrap_or_else(|| self.config.model.clone());
        // Refuse an unpriced model before spending anything.
        let requested_price = self.price(&model)?;
        let completion: Completion = self.api.post("chat/completions", &self.body(&request, &model)).await?;

        let choice = completion
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| RoninError::provider("openai", "the response had no choices"))?;
        let usage = completion.usage.map_or_else(TokenUsage::default, |u| TokenUsage {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
        });
        let served = if completion.model.is_empty() {
            model
        } else {
            completion.model
        };
        // A dated snapshot may carry its own price; fall back to what was requested.
        let price = self.price(&served).unwrap_or(requested_price);

        let mut finish_reason = finish(choice.finish_reason.as_deref());
        let mut content = choice.message.content.unwrap_or_default();
        if content.is_empty()
            && let Some(refusal) = choice.message.refusal.filter(|r| !r.is_empty())
        {
            content = refusal;
            finish_reason = FinishReason::ContentFilter;
        }
        let tool_calls = choice
            .message
            .tool_calls
            .into_iter()
            .map(|c| ToolCall {
                id: c.id,
                name: c.function.name,
                // Malformed arguments are kept as text for the caller to report, not dropped.
                arguments: serde_json::from_str(&c.function.arguments).unwrap_or(Value::String(c.function.arguments)),
            })
            .collect();
        Ok(ChatResponse {
            cost: price.cost(&usage),
            model: served,
            content,
            tool_calls,
            usage,
            finish_reason,
        })
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(self.config.embed_batch) {
            // The API rejects empty strings.
            let input: Vec<&str> = batch
                .iter()
                .map(|t| if t.trim().is_empty() { " " } else { t.as_str() })
                .collect();
            let mut body = json!({ "model": self.config.embedding_model, "input": input });
            if self.config.send_dimensions {
                body["dimensions"] = json!(self.config.embedding_dimensions);
            }
            let mut reply: Embeddings = self.api.post("embeddings", &body).await?;
            if reply.data.len() != batch.len() {
                return Err(RoninError::provider(
                    "openai",
                    format!(
                        "embeddings: asked for {} vectors, got {}",
                        batch.len(),
                        reply.data.len()
                    ),
                ));
            }
            reply.data.sort_by_key(|e| e.index);
            for e in reply.data {
                if e.embedding.len() != self.config.embedding_dimensions {
                    return Err(RoninError::provider(
                        "openai",
                        format!(
                            "embeddings: `{}` returned {} dimensions, configured {}",
                            self.config.embedding_model,
                            e.embedding.len(),
                            self.config.embedding_dimensions
                        ),
                    ));
                }
                out.push(e.embedding);
            }
        }
        Ok(out)
    }

    fn embedding_dimensions(&self) -> usize {
        self.config.embedding_dimensions
    }
}

#[cfg(test)]
mod local_server_tests {
    use super::*;

    #[test]
    fn servers_on_this_computer_are_recognised() {
        for url in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:1234/v1",
            "http://[::1]:8080/v1",
            "http://LOCALHOST/v1",
            "http://ollama.localhost/v1",
        ] {
            assert!(is_local_server(url), "{url}");
        }
        for url in [
            "https://api.openai.com/v1",
            "https://localhost.example.com/v1",
            "http://10.0.0.5:11434/v1",
            "https://user@127.example.org/v1",
        ] {
            assert!(!is_local_server(url), "{url}");
        }
    }

    /// The local defaults apply only when the user left `[llm.openai.http]` alone.
    #[test]
    fn local_servers_wait_long_and_do_not_retry_unless_configured() {
        let mut config = OpenAiConfig {
            base_url: "http://localhost:11434/v1".into(),
            model: "qwen2.5:7b".into(),
            ..OpenAiConfig::default()
        };
        let http = local_http(&config);
        assert_eq!((http.timeout_secs, http.max_retries), (LOCAL_TIMEOUT_SECS, 0));

        config.http.timeout_secs = 120;
        assert_eq!(local_http(&config).timeout_secs, 120, "the user's setting wins");

        let hosted = OpenAiConfig {
            model: "gpt-4.1".into(),
            ..OpenAiConfig::default()
        };
        assert_eq!(local_http(&hosted), hosted.http, "hosted APIs keep their defaults");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::budget::Usd;
    use ronin_core::traits::llm::ToolSpec;

    fn llm(config: OpenAiConfig) -> OpenAiLlm {
        OpenAiLlm::new(config, Some(Secret::new("sk-test-key-000000000000000000"))).unwrap()
    }

    fn priced() -> OpenAiConfig {
        let mut config = OpenAiConfig {
            model: "chat-model".into(),
            ..Default::default()
        };
        let price = ModelPricing::new(Usd::from_dollars(1.0), Usd::from_dollars(4.0));
        config.pricing.insert("chat-model".into(), price);
        config.pricing.insert(
            "chat".into(),
            ModelPricing::new(Usd::from_dollars(9.0), Usd::from_dollars(9.0)),
        );
        config
    }

    #[test]
    fn prices_exact_then_longest_prefix() {
        let llm = llm(priced());
        assert_eq!(llm.price("chat-model").unwrap().input_per_mtok, Usd::from_dollars(1.0));
        assert_eq!(
            llm.price("chat-model-2026-01-01").unwrap().input_per_mtok,
            Usd::from_dollars(1.0)
        );
        assert_eq!(llm.price("chat-other").unwrap().input_per_mtok, Usd::from_dollars(9.0));
        assert!(matches!(llm.price("embed-model"), Err(RoninError::Config(_))));
    }

    #[test]
    fn construction_checks_the_essentials() {
        assert!(
            OpenAiLlm::new(OpenAiConfig::default(), Some(Secret::new("sk-x-123456"))).is_err(),
            "no model"
        );
        let unpriced = OpenAiConfig {
            model: "m".into(),
            ..Default::default()
        };
        assert!(
            OpenAiLlm::new(unpriced.clone(), Some(Secret::new("sk-x-123456"))).is_err(),
            "no price"
        );
        assert!(OpenAiLlm::new(priced(), None).is_err(), "api.openai.com needs a key");
        let local = OpenAiConfig {
            base_url: "http://localhost:11434/v1".into(),
            allow_unpriced: true,
            ..unpriced
        };
        assert!(OpenAiLlm::new(local, None).is_ok());
    }

    #[test]
    fn maps_requests_to_the_wire_format() {
        let mut config = priced();
        config.max_tokens_field = MaxTokensField::MaxTokens;
        config.supports_temperature = false;
        let llm = llm(config);
        let request = ChatRequest::new(vec![
            ChatMessage::system("rules"),
            ChatMessage {
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "a" }),
                }],
                ..ChatMessage::assistant("")
            },
            ChatMessage::tool_result("c1", "file text"),
        ])
        .with_temperature(0.1)
        .with_max_tokens(50)
        .with_tools(vec![ToolSpec {
            name: "read".into(),
            description: "Read".into(),
            parameters: json!({}),
        }])
        .with_response_format(ResponseFormat::JsonSchema {
            name: "edit plan!".into(),
            schema: json!({}),
        });
        let body = llm.body(&request, "chat-model");
        assert_eq!(body["max_tokens"], 50);
        assert!(body.get("max_completion_tokens").is_none() && body.get("temperature").is_none());
        assert_eq!(body["messages"][1]["content"], Value::Null);
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"a"}"#
        );
        assert_eq!(
            body["messages"][2],
            json!({ "role": "tool", "tool_call_id": "c1", "content": "file text" })
        );
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["response_format"]["json_schema"]["name"], "editplan");
    }
}
