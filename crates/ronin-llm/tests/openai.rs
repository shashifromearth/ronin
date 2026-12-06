//! OpenAiLlm against a mock Chat Completions / Embeddings API.

use ronin_core::RoninError;
use ronin_core::budget::Usd;
use ronin_core::secret::Secret;
use ronin_core::traits::llm::{
    ChatMessage, ChatRequest, FinishReason, LlmProvider, ModelPricing, ResponseFormat, ToolSpec,
};
use ronin_http::HttpConfig;
use ronin_llm::{OpenAiConfig, OpenAiLlm};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-proj-testkey0123456789abcdefghijklmn";

fn config(server: &MockServer) -> OpenAiConfig {
    let mut config = OpenAiConfig {
        base_url: format!("{}/v1", server.uri()),
        model: "chat-model".into(),
        embedding_model: "embed-model".into(),
        embedding_dimensions: 3,
        embed_batch: 2,
        project: Some("proj_ronin".into()),
        http: HttpConfig {
            max_retries: 1,
            backoff_ms: 10,
            ..HttpConfig::default()
        },
        ..Default::default()
    };
    config.pricing.insert(
        "chat-model".into(),
        ModelPricing::new(Usd::from_dollars(2.0), Usd::from_dollars(8.0)),
    );
    config
}

fn llm(server: &MockServer) -> OpenAiLlm {
    OpenAiLlm::new(config(server), Some(Secret::new(KEY))).unwrap()
}

fn completion(message: Value, finish: &str) -> Value {
    json!({
        "id": "chatcmpl-1",
        "model": "chat-model-2026-01-01",
        "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
        "usage": { "prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500 }
    })
}

#[tokio::test]
async fn completes_with_structured_output_and_prices_the_call() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .and(header("openai-project", "proj_ronin"))
        .and(body_partial_json(json!({
            "model": "chat-model",
            "messages": [{ "role": "system", "content": "rules" }, { "role": "user", "content": "plan it" }],
            "temperature": 0.1,
            "max_completion_tokens": 600,
            "response_format": { "type": "json_schema", "json_schema": { "name": "plan" } }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion(
            json!({ "role": "assistant", "content": "{\"steps\": []}" }),
            "stop",
        )))
        .expect(1)
        .mount(&server)
        .await;

    let request = ChatRequest::new(vec![ChatMessage::system("rules"), ChatMessage::user("plan it")])
        .with_temperature(0.1)
        .with_max_tokens(600)
        .with_response_format(ResponseFormat::JsonSchema {
            name: "plan".into(),
            schema: json!({ "type": "object" }),
        });
    let reply = llm(&server).complete(request).await.unwrap();
    assert_eq!(reply.content, "{\"steps\": []}");
    assert_eq!(reply.model, "chat-model-2026-01-01");
    assert_eq!(reply.finish_reason, FinishReason::Stop);
    assert_eq!((reply.usage.prompt_tokens, reply.usage.completion_tokens), (1000, 500));
    // 1000 × $2/M + 500 × $8/M, priced by prefix from the dated snapshot name.
    assert_eq!(reply.cost, Usd::from_dollars(0.006));
}

#[tokio::test]
async fn returns_tool_calls_with_parsed_arguments() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({
            "tools": [{ "type": "function", "function": { "name": "read_file" } }]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion(
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    { "id": "call_1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } },
                    { "id": "call_2", "type": "function", "function": { "name": "read_file", "arguments": "{not json" } }
                ]
            }),
            "tool_calls",
        )))
        .mount(&server)
        .await;

    let request = ChatRequest::new(vec![ChatMessage::user("look")]).with_tools(vec![ToolSpec {
        name: "read_file".into(),
        description: "Read a file".into(),
        parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
    }]);
    let reply = llm(&server).complete(request).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
    assert_eq!(reply.content, "");
    assert_eq!(reply.tool_calls[0].arguments, json!({ "path": "src/lib.rs" }));
    assert_eq!(
        reply.tool_calls[1].arguments,
        json!("{not json"),
        "kept for the caller to report"
    );
}

#[tokio::test]
async fn refuses_unpriced_models_before_any_request() {
    let server = MockServer::start().await;
    let err = llm(&server)
        .complete(ChatRequest::new(vec![ChatMessage::user("hi")]).with_model("mystery-model"))
        .await
        .unwrap_err();
    assert!(matches!(err, RoninError::Config(_)), "{err}");
    assert!(server.received_requests().await.unwrap().is_empty(), "nothing spent");
}

#[tokio::test]
async fn refusals_read_as_content_filtered() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion(
            json!({ "role": "assistant", "content": null, "refusal": "I can't help with that." }),
            "stop",
        )))
        .mount(&server)
        .await;
    let reply = llm(&server)
        .complete(ChatRequest::new(vec![ChatMessage::user("x")]))
        .await
        .unwrap();
    assert_eq!(
        (reply.content.as_str(), reply.finish_reason),
        ("I can't help with that.", FinishReason::ContentFilter)
    );
}

#[tokio::test]
async fn retries_rate_limits_and_keeps_keys_out_of_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_json(json!({
                    "error": { "message": "Rate limit reached", "type": "requests" }
                })),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion(json!({ "role": "assistant", "content": "ok" }), "stop")),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": { "message": format!("Incorrect API key provided: {KEY}") }
        })))
        .mount(&server)
        .await;

    let llm = llm(&server);
    let ask = || ChatRequest::new(vec![ChatMessage::user("x")]);
    assert_eq!(llm.complete(ask()).await.unwrap().content, "ok");
    let err = llm.complete(ask()).await.unwrap_err().to_string();
    assert!(err.contains("401") && !err.contains(KEY), "{err}");
}

#[tokio::test]
async fn empty_choices_are_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "model": "chat-model", "choices": [] })))
        .mount(&server)
        .await;
    let err = llm(&server)
        .complete(ChatRequest::new(vec![ChatMessage::user("x")]))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no choices"), "{err}");
}

#[tokio::test]
async fn embeds_in_ordered_batches_and_checks_dimensions() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .and(body_partial_json(
            json!({ "model": "embed-model", "input": ["alpha", " "] }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                { "index": 1, "embedding": [0.0, 1.0, 0.0] },
                { "index": 0, "embedding": [1.0, 0.0, 0.0] }
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .and(body_partial_json(json!({ "input": ["gamma"] })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": [{ "index": 0, "embedding": [0.0, 0.0, 1.0] }] })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let llm = llm(&server);
    let vectors = llm
        .embed(&["alpha".into(), String::new(), "gamma".into()])
        .await
        .unwrap();
    assert_eq!(
        vectors,
        vec![vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0], vec![0.0, 0.0, 1.0]]
    );
    assert!(llm.embed(&[]).await.unwrap().is_empty());
    assert_eq!(llm.embedding_dimensions(), 3);

    let short = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": [{ "index": 0, "embedding": [1.0, 0.0] }] })),
        )
        .mount(&short)
        .await;
    let err = OpenAiLlm::new(config(&short), Some(Secret::new(KEY)))
        .unwrap()
        .embed(&["x".into()])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("returned 2 dimensions, configured 3"), "{err}");
}

#[tokio::test]
async fn local_servers_run_free_without_a_key() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion(json!({ "role": "assistant", "content": "hi" }), "stop")),
        )
        .mount(&server)
        .await;
    let config = OpenAiConfig {
        base_url: format!("{}/v1", server.uri()),
        model: "llama-local".into(),
        allow_unpriced: true,
        ..Default::default()
    };
    let llm = OpenAiLlm::new(config, None).unwrap();
    let reply = llm
        .complete(ChatRequest::new(vec![ChatMessage::user("x")]))
        .await
        .unwrap();
    assert_eq!(reply.cost, Usd::default());
    let sent = &server.received_requests().await.unwrap()[0];
    assert!(sent.headers.get("authorization").is_none(), "no credential to send");
}
