//! `LlmRouter`: several providers behind one `LlmProvider`.
//!
//! A request's model may name its provider: `anthropic:claude-haiku-5-5` goes to the provider
//! registered as `anthropic` with model `claude-haiku-5-5`. A model without a known prefix (or
//! none at all) goes to the default provider, so `llama3:8b` still reaches an Ollama-compatible
//! default. Embeddings come from the configured embedder, which may differ from the chat default
//! (Claude has no embeddings API).

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use ronin_core::traits::llm::{ChatRequest, ChatResponse, LlmKind, LlmProvider};
use ronin_core::{Result, RoninError};

pub struct LlmRouter {
    default: String,
    embedder: Option<String>,
    providers: BTreeMap<String, Arc<dyn LlmProvider>>,
}

impl LlmRouter {
    /// `default` must be one of `providers`; `embedder`, when set, too.
    pub fn new(
        default: impl Into<String>,
        embedder: Option<String>,
        providers: BTreeMap<String, Arc<dyn LlmProvider>>,
    ) -> Result<Self> {
        let default = default.into();
        for name in std::iter::once(&default).chain(embedder.as_ref()) {
            if !providers.contains_key(name) {
                return Err(RoninError::Config(format!("llm: provider `{name}` is not configured")));
            }
        }
        Ok(Self {
            default,
            embedder,
            providers,
        })
    }

    pub fn providers(&self) -> impl Iterator<Item = &str> {
        self.providers.keys().map(String::as_str)
    }

    /// Whether `spec` (`provider:model` or a bare model) can be routed.
    pub fn accepts(&self, spec: &str) -> bool {
        match spec.split_once(':') {
            Some((name, model)) if self.providers.contains_key(name) => !model.trim().is_empty(),
            _ => !spec.trim().is_empty(),
        }
    }

    fn route(&self, model: Option<&str>) -> (&Arc<dyn LlmProvider>, Option<String>) {
        if let Some((name, rest)) = model.and_then(|m| m.split_once(':'))
            && let Some(provider) = self.providers.get(name)
        {
            return (provider, Some(rest.to_string()));
        }
        (&self.providers[&self.default], model.map(str::to_string))
    }

    fn embedder(&self) -> Option<&Arc<dyn LlmProvider>> {
        self.embedder.as_ref().map(|name| &self.providers[name])
    }
}

#[async_trait]
impl LlmProvider for LlmRouter {
    fn kind(&self) -> LlmKind {
        self.providers[&self.default].kind()
    }

    fn default_model(&self) -> &str {
        self.providers[&self.default].default_model()
    }

    async fn complete(&self, mut request: ChatRequest) -> Result<ChatResponse> {
        let (provider, model) = self.route(request.model.as_deref());
        request.model = model;
        provider.complete(request).await
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        match self.embedder() {
            Some(embedder) => embedder.embed(texts).await,
            None => Err(RoninError::Unsupported(
                "no embeddings provider configured; memory uses keyword recall only".into(),
            )),
        }
    }

    fn embedding_dimensions(&self) -> usize {
        self.embedder().map_or(0, |e| e.embedding_dimensions())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::budget::Usd;
    use ronin_core::traits::llm::{ChatMessage, FinishReason, TokenUsage};

    struct Named(&'static str, LlmKind);

    #[async_trait]
    impl LlmProvider for Named {
        fn kind(&self) -> LlmKind {
            self.1
        }
        fn default_model(&self) -> &str {
            self.0
        }
        async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
            Ok(ChatResponse {
                model: request.model.unwrap_or_else(|| format!("{}-default", self.0)),
                content: self.0.into(),
                tool_calls: Vec::new(),
                usage: TokenUsage::default(),
                finish_reason: FinishReason::Stop,
                cost: Usd::ZERO,
            })
        }
        async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![1.0; 3]).collect())
        }
        fn embedding_dimensions(&self) -> usize {
            3
        }
    }

    fn router(embedder: Option<&str>) -> LlmRouter {
        let mut providers: BTreeMap<String, Arc<dyn LlmProvider>> = BTreeMap::new();
        providers.insert("anthropic".into(), Arc::new(Named("anthropic", LlmKind::Anthropic)));
        providers.insert("openai".into(), Arc::new(Named("openai", LlmKind::OpenAi)));
        LlmRouter::new("anthropic", embedder.map(str::to_string), providers).unwrap()
    }

    async fn ask(router: &LlmRouter, model: Option<&str>) -> (String, String) {
        let mut request = ChatRequest::new(vec![ChatMessage::user("hi")]);
        request.model = model.map(str::to_string);
        let r = router.complete(request).await.unwrap();
        (r.content, r.model)
    }

    #[tokio::test]
    async fn routes_by_provider_prefix_else_to_the_default() {
        let r = router(Some("openai"));
        assert_eq!(ask(&r, None).await, ("anthropic".into(), "anthropic-default".into()));
        assert_eq!(ask(&r, Some("openai:gpt-x")).await, ("openai".into(), "gpt-x".into()));
        assert_eq!(
            ask(&r, Some("llama3:8b")).await,
            ("anthropic".into(), "llama3:8b".into()),
            "an unknown prefix is part of the model name"
        );
        assert_eq!(r.kind(), LlmKind::Anthropic);
        assert_eq!(r.embed(&["a".into()]).await.unwrap().len(), 1);
        assert_eq!(r.embedding_dimensions(), 3);
        assert!(r.accepts("openai:gpt-x") && !r.accepts("openai:") && r.accepts("claude-haiku-5-5"));
    }

    #[tokio::test]
    async fn no_embedder_is_unsupported_not_an_outage() {
        let r = router(None);
        assert!(matches!(r.embed(&["a".into()]).await, Err(RoninError::Unsupported(_))));
    }

    #[test]
    fn unknown_providers_are_config_errors() {
        let providers: BTreeMap<String, Arc<dyn LlmProvider>> = BTreeMap::new();
        assert!(LlmRouter::new("anthropic", None, providers).is_err());
    }
}
