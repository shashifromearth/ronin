//! `AnthropicLlm`: Claude through the Anthropic Messages API (`POST /v1/messages`), over raw
//! HTTP (there is no official Rust SDK).
//!
//! * **Thinking is the model's call.** Current Claude models think adaptively and reject
//!   `temperature` and thinking budgets, so neither is sent; depth is `effort`
//!   (`output_config.effort`). Thinking tokens count against `max_tokens`, so the configured
//!   `max_tokens` is a floor for every request.
//! * **Structured output** uses `output_config.format` with the request's JSON schema, made to
//!   fit the API's schema subset (closed objects, no numeric or length constraints).
//! * **Refusals** (`stop_reason: "refusal"`) surface as [`FinishReason::ContentFilter`]. With
//!   `refusal_fallback` (on by default) the API re-runs a declined request on a fallback model
//!   inside the same call; the response's `model` says who answered and is priced as such.
//! * **Prompt caching** is on by default (top-level `cache_control`): Ronin's prompts share long
//!   prefixes across steps. Budgets stay conservative: cache writes are priced at 1.25× input
//!   and cache reads at the full input price.
//! * No embeddings API: pair it with an embedder (`[llm] embeddings`) for vector memory, or
//!   memory falls back to keyword (BM25) recall.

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

/// The `anthropic-version` header.
pub const API_VERSION: &str = "2026-10-21";
/// Beta that enables server-side refusal fallbacks (`fallbacks: "default"`).
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnthropicConfig {
    /// `https://api.anthropic.com/v1`, or a gateway that speaks the Messages API.
    pub base_url: String,
    /// The model used when a request names none.
    pub model: String,
    /// `low`, `medium`, `high`, `xhigh` or `max`. Unset leaves the model's default (which is
    /// `medium` on some models: set it).
    pub effort: Option<String>,
    /// Output token floor for every request; thinking tokens count against it.
    pub max_tokens: u32,
    /// Re-run a refused request on a fallback model inside the same call.
    pub refusal_fallback: bool,
    /// Cache the shared prompt prefix between calls.
    pub prompt_caching: bool,
    /// Constrain JSON replies with `output_config.format`. Off: the schema goes in the prompt.
    pub structured_outputs: bool,
    /// Price per model, matched exactly, then by the longest prefix.
    pub pricing: BTreeMap<String, ModelPricing>,
    /// Treat models without a price as free instead of refusing them.
    pub allow_unpriced: bool,
    pub http: HttpConfig,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.anthropic.com/v1".into(),
            model: "claude-opus-5-5".into(),
            effort: Some("high".into()),
            max_tokens: 16_000,
            refusal_fallback: true,
            prompt_caching: true,
            structured_outputs: true,
            pricing: BTreeMap::new(),
            allow_unpriced: false,
            // A long, thoughtful edit can take minutes.
            http: HttpConfig {
                timeout_secs: 600,
                ..HttpConfig::default()
            },
        }
    }
}

pub struct AnthropicLlm {
    api: HttpClient,
    config: AnthropicConfig,
}

impl AnthropicLlm {
    pub fn new(config: AnthropicConfig, api_key: Option<Secret>) -> Result<Self> {
        if config.model.trim().is_empty() {
            return Err(RoninError::Config("anthropic: set `model`".into()));
        }
        if config.max_tokens == 0 {
            return Err(RoninError::Config("anthropic: max_tokens must be positive".into()));
        }
        if let Some(effort) = &config.effort
            && !EFFORTS.contains(&effort.as_str())
        {
            return Err(RoninError::Config(format!(
                "anthropic: effort must be one of {}, got `{effort}`",
                EFFORTS.join(", ")
            )));
        }
        let auth = match api_key {
            Some(key) if !key.is_empty() => Auth::ApiKeyHeader { name: "x-api-key", key },
            _ if config.base_url.contains("api.anthropic.com") => {
                return Err(RoninError::Config(
                    "anthropic: an API key is required (secret anthropic_api_key)".into(),
                ));
            }
            _ => Auth::None,
        };
        let mut headers: Vec<(&'static str, &str)> = vec![("anthropic-version", API_VERSION)];
        if config.refusal_fallback {
            headers.push(("anthropic-beta", FALLBACK_BETA));
        }
        let api = HttpClient::with_headers("anthropic", &config.base_url, auth, config.http.clone(), &headers)?;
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
                "anthropic: no price configured for model `{model}`; add it under [llm.anthropic.pricing] so \
                 budgets can be enforced"
            ))),
        }
    }

    pub(crate) fn body(&self, request: &ChatRequest, model: &str) -> Value {
        let mut system: Vec<String> = request
            .messages
            .iter()
            .filter(|m| m.role == Role::System && !m.content.trim().is_empty())
            .map(|m| m.content.clone())
            .collect();
        let schema = match &request.response_format {
            ResponseFormat::JsonSchema { schema, .. } => Some(schema),
            _ => None,
        };
        let constrained = self.config.structured_outputs && schema.is_some();
        match (&request.response_format, constrained) {
            (ResponseFormat::Json, _) => system.push("Reply with a single JSON object and nothing else.".into()),
            (ResponseFormat::JsonSchema { schema, .. }, false) => system.push(format!(
                "Reply with a single JSON object and nothing else, matching this JSON Schema:\n{schema}"
            )),
            _ => {}
        }

        let mut body = Map::new();
        body.insert("model".into(), json!(model));
        let max_tokens = request.max_tokens.unwrap_or(0).max(self.config.max_tokens);
        body.insert("max_tokens".into(), json!(max_tokens));
        if !system.is_empty() {
            body.insert("system".into(), json!(system.join("\n\n")));
        }
        body.insert("messages".into(), Value::Array(turns(&request.messages)));
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.parameters }))
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }
        let mut output = Map::new();
        if let Some(effort) = &self.config.effort {
            output.insert("effort".into(), json!(effort));
        }
        if let (Some(schema), true) = (schema, constrained) {
            output.insert(
                "format".into(),
                json!({ "type": "json_schema", "schema": fit_schema(schema.clone()) }),
            );
        }
        if !output.is_empty() {
            body.insert("output_config".into(), Value::Object(output));
        }
        if !request.stop.is_empty() {
            body.insert("stop_sequences".into(), json!(request.stop));
        }
        if self.config.prompt_caching {
            body.insert("cache_control".into(), json!({ "type": "ephemeral" }));
        }
        if self.config.refusal_fallback {
            body.insert("fallbacks".into(), json!("default"));
        }
        Value::Object(body)
    }
}

/// Messages API turns: system prompts lifted out, tool results as user `tool_result` blocks,
/// tool calls as assistant `tool_use` blocks, and consecutive turns of one role merged.
fn turns(messages: &[ChatMessage]) -> Vec<Value> {
    let mut out: Vec<(String, Vec<Value>)> = Vec::new();
    for m in messages {
        let (role, blocks) = match m.role {
            Role::System => continue,
            Role::User => ("user", text_block(&m.content)),
            Role::Tool => (
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
                    "content": m.content,
                })],
            ),
            Role::Assistant => {
                let mut blocks = text_block(&m.content);
                blocks.extend(m.tool_calls.iter().map(|c| {
                    let input = match &c.arguments {
                        Value::Object(_) => c.arguments.clone(),
                        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                        _ => json!({}),
                    };
                    json!({ "type": "tool_use", "id": c.id, "name": c.name, "input": input })
                }));
                ("assistant", blocks)
            }
        };
        if blocks.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some((last, existing)) if last == role => existing.extend(blocks),
            _ => out.push((role.to_string(), blocks)),
        }
    }
    out.into_iter()
        .map(|(role, content)| json!({ "role": role, "content": content }))
        .collect()
}

fn text_block(text: &str) -> Vec<Value> {
    if text.trim().is_empty() {
        Vec::new()
    } else {
        vec![json!({ "type": "text", "text": text })]
    }
}

/// Makes a JSON Schema fit the structured-output subset: every object closed
/// (`additionalProperties: false`) and numeric, length and array-size constraints dropped (the
/// caller validates what it needs).
pub fn fit_schema(mut schema: Value) -> Value {
    const DROP: &[&str] = &[
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "minLength",
        "maxLength",
        "pattern",
        "minItems",
        "maxItems",
        "uniqueItems",
        "minProperties",
        "maxProperties",
    ];
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for key in DROP {
                    map.remove(*key);
                }
                let is_object = map.get("type").is_some_and(|t| t == "object") || map.contains_key("properties");
                if is_object {
                    map.insert("additionalProperties".into(), Value::Bool(false));
                }
                for v in map.values_mut() {
                    walk(v);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut schema);
    schema
}

#[derive(Debug, Deserialize)]
struct Message {
    #[serde(default)]
    model: String,
    #[serde(default)]
    content: Vec<Value>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    stop_details: Option<Value>,
    #[serde(default)]
    usage: Usage,
}

#[derive(Debug, Default, Deserialize)]
struct Usage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
}

fn finish(reason: Option<&str>) -> FinishReason {
    match reason {
        Some("end_turn" | "stop_sequence") | None => FinishReason::Stop,
        Some("max_tokens" | "model_context_window_exceeded") => FinishReason::Length,
        Some("tool_use") => FinishReason::ToolCalls,
        Some("refusal") => FinishReason::ContentFilter,
        Some(_) => FinishReason::Other,
    }
}

#[async_trait]
impl LlmProvider for AnthropicLlm {
    fn kind(&self) -> LlmKind {
        LlmKind::Anthropic
    }

    fn default_model(&self) -> &str {
        &self.config.model
    }

    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        let model = request.model.clone().unwrap_or_else(|| self.config.model.clone());
        let requested_price = self.price(&model)?;
        let message: Message = self.api.post("messages", &self.body(&request, &model)).await?;

        let mut content = String::new();
        let mut tool_calls = Vec::new();
        for block in &message.content {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => content.push_str(block.get("text").and_then(Value::as_str).unwrap_or("")),
                Some("tool_use") => tool_calls.push(ToolCall {
                    id: block.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                    name: block.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                    arguments: block.get("input").cloned().unwrap_or_else(|| json!({})),
                }),
                // Thinking, fallback markers and anything newer: not part of the answer.
                _ => {}
            }
        }
        let finish_reason = finish(message.stop_reason.as_deref());
        if finish_reason == FinishReason::ContentFilter && content.trim().is_empty() {
            let why = message
                .stop_details
                .as_ref()
                .and_then(|d| d.get("explanation").and_then(Value::as_str))
                .unwrap_or("the model declined the request");
            content = format!("[refused] {why}");
        }

        let u = &message.usage;
        let created = u.cache_creation_input_tokens.unwrap_or(0);
        let read = u.cache_read_input_tokens.unwrap_or(0);
        let usage = TokenUsage {
            prompt_tokens: u.input_tokens + created + read,
            completion_tokens: u.output_tokens,
        };
        let served = if message.model.is_empty() { model } else { message.model };
        let price = self.price(&served).unwrap_or(requested_price);
        // Conservative: writes at 1.25× input, reads at the full input price.
        let billed = TokenUsage {
            prompt_tokens: u.input_tokens + read + created + created.div_ceil(4),
            completion_tokens: u.output_tokens,
        };
        Ok(ChatResponse {
            cost: price.cost(&billed),
            model: served,
            content,
            tool_calls,
            usage,
            finish_reason,
        })
    }

    async fn embed(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Err(RoninError::Unsupported(
            "anthropic has no embeddings API; set [llm] embeddings to a provider that does".into(),
        ))
    }

    fn embedding_dimensions(&self) -> usize {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::budget::Usd;
    use ronin_core::traits::llm::ToolSpec;

    fn llm(config: AnthropicConfig) -> AnthropicLlm {
        AnthropicLlm::new(config, Some(Secret::new("sk-ant-test-0000000000000000"))).unwrap()
    }

    fn priced() -> AnthropicConfig {
        let mut config = AnthropicConfig::default();
        config.pricing.insert(
            "claude-opus-5-5".into(),
            ModelPricing::new(Usd::from_dollars(4.0), Usd::from_dollars(20.0)),
        );
        config
    }

    #[test]
    fn construction_checks_the_essentials() {
        assert!(
            AnthropicLlm::new(priced(), None).is_err(),
            "api.anthropic.com needs a key"
        );
        assert!(
            AnthropicLlm::new(AnthropicConfig::default(), Some(Secret::new("sk-ant-x-1234567"))).is_err(),
            "no price"
        );
        let bad_effort = AnthropicConfig {
            effort: Some("turbo".into()),
            ..priced()
        };
        assert!(AnthropicLlm::new(bad_effort, Some(Secret::new("sk-ant-x-1234567"))).is_err());
        let gateway = AnthropicConfig {
            base_url: "http://localhost:4000/v1".into(),
            allow_unpriced: true,
            ..AnthropicConfig::default()
        };
        assert!(AnthropicLlm::new(gateway, None).is_ok());
    }

    #[test]
    fn maps_requests_to_the_messages_api() {
        let llm = llm(priced());
        let request = ChatRequest::new(vec![
            ChatMessage::system("rules"),
            ChatMessage::user("plan it"),
            ChatMessage {
                tool_calls: vec![ToolCall {
                    id: "toolu_1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "a" }),
                }],
                ..ChatMessage::assistant("")
            },
            ChatMessage::tool_result("toolu_1", "file text"),
            ChatMessage::user("now edit"),
        ])
        .with_temperature(0.2)
        .with_max_tokens(500)
        .with_tools(vec![ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        }])
        .with_response_format(ResponseFormat::JsonSchema {
            name: "plan".into(),
            schema: json!({ "type": "object", "properties": { "n": { "type": "integer", "minimum": 1 } } }),
        });
        let body = llm.body(&request, "claude-opus-5-5");
        assert_eq!(body["system"], "rules");
        assert_eq!(body["max_tokens"], 16_000, "the floor leaves room for thinking");
        assert!(body.get("temperature").is_none() && body.get("thinking").is_none());
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "tool result and next user turn merge: {messages:?}");
        assert_eq!(messages[1]["content"][0]["type"], "tool_use");
        assert_eq!(messages[1]["content"][0]["input"]["path"], "a");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][1]["text"], "now edit");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(body["output_config"]["effort"], "high");
        let schema = &body["output_config"]["format"]["schema"];
        assert_eq!(schema["additionalProperties"], false);
        assert!(schema["properties"]["n"].get("minimum").is_none());
        assert_eq!(body["cache_control"]["type"], "ephemeral");
        assert_eq!(body["fallbacks"], "default");
    }

    #[test]
    fn without_structured_outputs_the_schema_goes_in_the_prompt() {
        let llm = llm(AnthropicConfig {
            structured_outputs: false,
            refusal_fallback: false,
            prompt_caching: false,
            effort: None,
            ..priced()
        });
        let request =
            ChatRequest::new(vec![ChatMessage::user("go")]).with_response_format(ResponseFormat::JsonSchema {
                name: "x".into(),
                schema: json!({ "type": "object" }),
            });
        let body = llm.body(&request, "claude-opus-5-5");
        assert!(body["system"].as_str().unwrap().contains("JSON Schema"));
        assert!(body.get("output_config").is_none());
        assert!(body.get("fallbacks").is_none() && body.get("cache_control").is_none());
    }
}
