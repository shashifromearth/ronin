//! LLM providers behind `ronin_core::traits::llm::LlmProvider`.
//!
//! Shipped: [`OpenAiLlm`] (OpenAI and OpenAI-compatible servers: vLLM, LM Studio, Ollama's
//! `/v1`), [`AnthropicLlm`] (Claude, through the Messages API) and [`LlmRouter`], which puts
//! several of them behind one provider so each mode can use its own model.
//!
//! Callers inside a run never use a provider directly: `RunContext::llm` redacts the prompt,
//! checks the budget, wraps the call in a circuit breaker and records the cost.

pub mod anthropic;
pub mod openai;
pub mod router;

pub use anthropic::{AnthropicConfig, AnthropicLlm};
pub use openai::{MaxTokensField, OpenAiConfig, OpenAiLlm};
pub use router::LlmRouter;
