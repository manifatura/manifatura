use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use manifatura_core::*;
use manifatura_providers::compat::{Compat, ReasoningReplay};
use manifatura_providers::{Api, ModelOverride, Models, OpenAi, ProviderConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A canned HTTP response: status, extra headers, and body chunks written with a flush between
/// each (so SSE events arrive split across reads).
struct Canned {
    status: u16,
    headers: Vec<(&'static str, String)>,
    chunks: Vec<String>,
}

/// A chunk that keeps the response open, so a test can abort mid-stream.
#[cfg_attr(not(feature = "anthropic"), allow(dead_code))]
const HOLD: &str = "\u{0}hold";

fn sse(chunks: Vec<String>) -> Canned {
    Canned {
        status: 200,
        headers: vec![("content-type", "text/event-stream".into())],
        chunks,
    }
}

#[derive(Clone, Default)]
struct Mock {
    responses: Arc<Mutex<VecDeque<Canned>>>,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Mock {
    async fn start(responses: Vec<Canned>) -> (Self, String) {
        let mock = Mock {
            responses: Arc::new(Mutex::new(responses.into())),
            ..Default::default()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let m = mock.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let m = m.clone();
                tokio::spawn(async move {
                    let (head, body) = read_request(&mut sock).await;
                    m.requests
                        .lock()
                        .unwrap()
                        .push((head, serde_json::from_slice(&body).unwrap_or(Value::Null)));
                    let c = m
                        .responses
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unexpected request");
                    let mut out = format!(
                        "HTTP/1.1 {} X\r\ntransfer-encoding: chunked\r\nconnection: close\r\n",
                        c.status
                    );
                    for (k, v) in &c.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    sock.write_all(out.as_bytes()).await.unwrap();
                    for chunk in c.chunks {
                        if chunk == HOLD {
                            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                        }
                        let framed = format!("{:x}\r\n{chunk}\r\n", chunk.len());
                        sock.write_all(framed.as_bytes()).await.unwrap();
                        sock.flush().await.unwrap();
                        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                    }
                    let _ = sock.write_all(b"0\r\n\r\n").await;
                });
            }
        });
        (mock, url)
    }

    fn requests(&self) -> Vec<(String, Value)> {
        self.requests.lock().unwrap().clone()
    }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = sock.read(&mut tmp).await.unwrap();
        buf.extend_from_slice(&tmp[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let len = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while buf.len() < end + 4 + len {
                let n = sock.read(&mut tmp).await.unwrap();
                buf.extend_from_slice(&tmp[..n]);
            }
            return (head, buf[end + 4..end + 4 + len].to_vec());
        }
    }
}

fn request() -> ModelRequest {
    let messages = vec![
        Message::user("look up 42"),
        Message::new(
            Role::Assistant,
            vec![Content::ToolCall {
                id: "t0".into(),
                name: "lookup".into(),
                input: json!({"id": "1"}),
            }],
        ),
        Message::new(
            Role::Tool,
            vec![Content::ToolResult {
                call_id: "t0".into(),
                output: "nothing".into(),
                is_error: true,
                media: vec![],
            }],
        ),
        Message::system_note("Tools now available: refund."),
    ];
    ModelRequest::new("m", messages)
        .system("Be brief.")
        .tools(vec![ToolSpec::new(
            "lookup",
            "Look up.",
            json!({"type": "object"}),
        )])
        .max_tokens(100)
}

async fn collect(p: &dyn Provider, req: ModelRequest) -> (Vec<StreamEvent>, Response) {
    let mut s = p.stream(req, Abort::new());
    let mut events = Vec::new();
    while let Some(e) = s.next().await {
        if let StreamEvent::Done(r) = e {
            return (events, r);
        }
        events.push(e);
    }
    panic!("stream ended without Done");
}

#[cfg(feature = "vertex")]
#[tokio::test]
async fn vertex_key_and_signed_parallel_calls_round_trip() {
    google_round_trip("/publishers/google", |url| {
        manifatura_providers::Vertex::key("secret").base_url(url)
    })
    .await;
}

#[cfg(feature = "gemini")]
#[tokio::test]
async fn gemini_studio_key_and_signed_parallel_calls_round_trip() {
    google_round_trip("/v1beta", |url| {
        manifatura_providers::Gemini::key("secret").base_url(format!("{url}/v1beta/"))
    })
    .await;
}

#[cfg(feature = "vertex")]
async fn google_round_trip<P: Provider>(prefix: &str, provider: impl FnOnce(String) -> P) {
    let parts = json!([
        {"text":"plan","thought":true,"thoughtSignature":"a"},
        {"text":"checking","thoughtSignature":"b"},
        {"functionCall":{"name":"lookup","args":{"id":1}},"thoughtSignature":"c"},
        {"functionCall":{"name":"lookup","args":{"id":2}}}
    ]);
    let event = json!({"candidates":[{"content":{"parts":parts},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":17,"cachedContentTokenCount":5,"thoughtsTokenCount":7,"candidatesTokenCount":8}});
    let (mock, url) = Mock::start(vec![
        sse(vec!["dat".into(), format!("a: {event}\n\n")]),
        sse(vec![]),
    ])
    .await;
    let p = provider(url);
    let mut req = request();
    req.model = "gemini-3-flash-preview".into();
    req.reasoning = Some(Effort::High);
    let (_, r) = collect(&p, req.clone()).await;
    assert_eq!(r.stop, StopReason::ToolUse);
    assert_eq!(
        (r.usage.input, r.usage.cache_read, r.usage.output),
        (12, 5, 15)
    );
    let calls = r.message.tool_calls();
    assert_ne!(calls[0].id, calls[1].id);
    req.messages
        .push(serde_json::from_value(serde_json::to_value(r.message).unwrap()).unwrap());
    req.messages.push(Message::new(
        Role::Tool,
        calls
            .into_iter()
            .map(|c| Content::ToolResult {
                call_id: c.id,
                output: "ok".into(),
                is_error: false,
                media: vec![],
            })
            .collect(),
    ));
    let (_, r) = collect(&p, req).await;
    assert!(matches!(
        r.stop,
        StopReason::Error(ProviderError {
            kind: ErrorKind::Network,
            ..
        })
    ));
    let (head, body) = &mock.requests()[1];
    assert!(head.starts_with(&format!(
        "POST {prefix}/models/gemini-3-flash-preview:streamGenerateContent?alt=sse "
    )));
    assert!(head.contains("x-goog-api-key: secret"));
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "HIGH"
    );
    assert_eq!(body["contents"][4]["parts"], parts);
    assert_eq!(
        body["contents"][5]["parts"][1]["functionResponse"]["name"],
        "lookup"
    );
}

#[cfg(feature = "vertex")]
#[tokio::test]
async fn vertex_gemini_four_uses_levels_not_budgets() {
    let (mock, url) = Mock::start(vec![sse(vec![])]).await;
    let p = manifatura_providers::Vertex::key("secret").base_url(url);
    let models = p.models().await.unwrap();
    for (id, extra) in [
        ("gemini-4-neon", true),
        ("gemini-4-hydrogen", true),
        ("gemini-4-carbon", false),
        ("gemini-4-argon", false),
    ] {
        let model = models.iter().find(|m| m.id == id).unwrap();
        assert!(model.reasoning.accepts(Effort::High));
        assert_eq!(model.reasoning.accepts(Effort::XHigh), extra);
    }
    assert!(p.model_info("gemini-3.1-pro-preview-customtools").is_some());
    assert!(p.model_info("gemini-2.5-flash-image").is_none());
    let mut req = request();
    req.model = "gemini-4-neon".into();
    req.reasoning = Some(Effort::XHigh);
    collect(&p, req).await;
    assert_eq!(
        mock.requests()[0].1["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts":true,"thinkingLevel":"XHIGH"})
    );
}

#[cfg(feature = "vertex")]
#[tokio::test]
async fn vertex_blocked_key_suggests_ai_studio_without_retrying() {
    let (mock, url) = Mock::start(vec![Canned {
        status: 403,
        ..sse(vec![
            r#"{"error":{"details":[{"reason":"API_KEY_SERVICE_BLOCKED"}]}}"#.into(),
        ])
    }])
    .await;
    let p = manifatura_providers::Vertex::key("secret").base_url(url);
    let (_, r) = collect(&p, request()).await;
    let StopReason::Error(e) = r.stop else {
        panic!("expected blocked key");
    };
    assert!(e.message.contains("AI Studio"));
    assert!(e.message.contains("HTTP 403"));
    assert_eq!(mock.requests().len(), 1);
}

#[cfg(feature = "vertex")]
#[tokio::test]
async fn vertex_input_limit_triggers_context_recovery() {
    let error = json!({"error":{"code":400,"message":"The input token count (101) exceeds the maximum number of tokens allowed (100)."}});
    let (_, url) = Mock::start(vec![Canned {
        status: 400,
        ..sse(vec![error.to_string()])
    }])
    .await;
    let (_, r) = collect(
        &manifatura_providers::Vertex::key("secret").base_url(url),
        request(),
    )
    .await;
    assert!(matches!(
        r.stop,
        StopReason::Error(ProviderError {
            kind: ErrorKind::ContextOverflow,
            ..
        })
    ));
}

#[cfg(feature = "vertex")]
#[tokio::test]
async fn vertex_refreshes_project_credentials_after_401() {
    use manifatura_providers::vertex::{BearerFuture, Credentials, Vertex};
    struct Tokens;
    impl Credentials for Tokens {
        fn bearer(&self, refused: bool) -> BearerFuture<'_> {
            Box::pin(async move { Ok(if refused { "new" } else { "old" }.into()) })
        }
    }
    assert!(Vertex::project("project", "other.host/", Tokens).is_err());
    let event = json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]});
    let (mock, url) = Mock::start(vec![
        Canned {
            status: 401,
            ..sse(vec![])
        },
        sse(vec![format!("data: {event}\n\n")]),
    ])
    .await;
    let p = Vertex::project("project", "global", Tokens)
        .unwrap()
        .base_url(url);
    let (_, r) = collect(&p, request()).await;
    assert_eq!(r.message.text(), "ok");
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .0
            .starts_with("POST /projects/project/locations/global/publishers/google/models/m:")
    );
    assert!(requests[0].0.contains("authorization: Bearer old"));
    assert!(requests[1].0.contains("authorization: Bearer new"));
}

#[tokio::test]
async fn openai_streams_text_and_split_tool_calls() {
    let d = |v: Value| format!("data: {v}\n\n");
    let chunks = vec![
        d(json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"On it."}}]})),
        d(
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"lookup","arguments":"{\"id\""}}]}}]}),
        ),
        d(
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\"42\"}"}}]}}]}),
        ),
        d(json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})),
        d(
            json!({"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":10}}}),
        ),
        "data: [DONE]\n\n".into(),
    ];
    let (mock, url) = Mock::start(vec![sse(chunks)]).await;
    let p = OpenAi::compatible(format!("{url}/v1")).key("sk-test");
    let (_, r) = collect(&p, request()).await;

    assert_eq!(r.stop, StopReason::ToolUse);
    assert_eq!(
        r.usage,
        Usage {
            input: 20,
            output: 7,
            cache_read: 10,
            cache_write: 0,
            ..Usage::default()
        }
    );
    assert_eq!(
        r.message.content[1],
        Content::ToolCall {
            id: "c1".into(),
            name: "lookup".into(),
            input: json!({"id": "42"})
        }
    );

    let (head, body) = &mock.requests()[0];
    assert!(head.starts_with("POST /v1/chat/completions"));
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer sk-test")
    );
    assert_eq!(body["max_tokens"], 100);
    let roles: Vec<&str> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "user"]);
    assert_eq!(
        body["messages"][2]["tool_calls"][0]["function"]["arguments"],
        "{\"id\":\"1\"}"
    );
    // An error result goes as it is: the API has no mark for it, and wording is the app's.
    assert_eq!(body["messages"][3]["content"], "nothing");
}

#[cfg(feature = "responses")]
#[tokio::test]
async fn responses_api_key_routes_a_qualified_model_and_streams_a_tool_call() {
    use manifatura_providers::responses::Responses;
    let chunks = [
        json!({"type":"response.output_item.added","item":{"type":"function_call","id":"item","call_id":"call","name":"lookup"}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"item","delta":"{\"id\":42}"}),
        json!({"type":"response.completed","response":{}}),
    ].map(|event| format!("data: {event}\n\n"));
    let (mock, url) = Mock::start(vec![sse(chunks.into())]).await;
    let models = Models::new().with(
        "openai",
        Responses::new(format!("{url}/v1")).key("test-key"),
    );
    let mut req = request();
    req.model = "openai/test-model".into();
    let (events, response) = collect(&models, req).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolCallStarted { name, .. } if name == "lookup"))
    );
    assert_eq!(response.stop, StopReason::ToolUse);
    assert_eq!(
        response.message.content[0],
        Content::ToolCall {
            id: "call".into(),
            name: "lookup".into(),
            input: json!({"id":42})
        }
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let (headers, body) = &requests[0];
    assert!(headers.starts_with("POST /v1/responses "));
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("authorization: bearer test-key")
    );
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["tools"][0]["type"], "function");
    // One cache key for the conversation, in the body and in the headers a ChatGPT sign-in
    // routes its prompt cache by.
    let key = body["prompt_cache_key"].as_str().unwrap();
    let headers = headers.to_ascii_lowercase();
    assert!(headers.contains(&format!("session_id: {key}")));
    assert!(headers.contains(&format!("conversation_id: {key}")));
}

#[tokio::test]
async fn a_429_is_sent_once_and_carries_the_wait_it_asked_for() {
    let busy = Canned {
        status: 429,
        headers: vec![("retry-after", "7".into())],
        chunks: vec!["{\"error\":\"slow down\"}".into()],
    };
    let (mock, url) = Mock::start(vec![busy]).await;
    let (_, r) = collect(&OpenAi::compatible(url), request()).await;
    match r.stop {
        StopReason::Error(e) => {
            assert_eq!(e.kind, ErrorKind::RateLimited);
            assert_eq!(e.retry_after, Some(std::time::Duration::from_secs(7)));
        }
        s => panic!("{s:?}"),
    }
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn context_overflow_is_classified_and_not_retried() {
    let bad = Canned {
        status: 400,
        headers: vec![],
        chunks: vec![json!({"error":{"code":"context_length_exceeded","message":"This model's maximum context length is 8192 tokens"}}).to_string()],
    };
    let (mock, url) = Mock::start(vec![bad]).await;
    let (_, r) = collect(&OpenAi::compatible(url), request()).await;
    match r.stop {
        StopReason::Error(e) => assert_eq!(e.kind, ErrorKind::ContextOverflow),
        s => panic!("{s:?}"),
    }
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn truncated_stream_is_an_error() {
    let (_, url) = Mock::start(vec![sse(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"par\"}}]}\n\n".into(),
    ])])
    .await;
    let (_, r) = collect(&OpenAi::compatible(url), request()).await;
    assert!(matches!(
        r.stop,
        StopReason::Error(ProviderError {
            kind: ErrorKind::Network,
            ..
        })
    ));
    assert_eq!(r.message.text(), "par");
}

#[tokio::test]
async fn models_routes_by_prefix() {
    let ok = sse(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"local\"},\"finish_reason\":\"stop\"}]}\n\n".into(),
        "data: [DONE]\n\n".into(),
    ]);
    let (mock, url) = Mock::start(vec![ok]).await;
    let models = Models::new()
        .with("llamacpp", OpenAi::compatible(url))
        .with_default("llamacpp/qwen3");
    assert_eq!(models.default_model().as_deref(), Some("llamacpp/qwen3"));
    let mut req = request();
    req.model = "llamacpp/qwen3".into();
    let (_, r) = collect(&models, req).await;
    assert_eq!(r.message.text(), "local");
    assert_eq!(mock.requests()[0].1["model"], "qwen3");

    let mut req = request();
    req.model = "nope/x".into();
    let (_, r) = collect(&models, req).await;
    assert!(matches!(
        r.stop,
        StopReason::Error(ProviderError {
            kind: ErrorKind::InvalidRequest,
            ..
        })
    ));
}

#[test]
fn model_info_takes_overrides_and_invents_nothing() {
    let m = Models::new()
        .with("llamacpp", OpenAi::compatible("http://x"))
        .with_override(
            "llamacpp",
            ModelOverride::new()
                .context_window(32_768)
                .max_output(8_192),
        )
        .with_override(
            "llamacpp/tiny",
            ModelOverride::new().context_window(4_096).max_output(1_024),
        );
    assert_eq!(
        m.model_info("llamacpp/qwen").unwrap().context_window,
        Some(32_768)
    );
    assert_eq!(
        m.model_info("llamacpp/tiny").unwrap().context_window,
        Some(4_096)
    );
    // Nothing known and nothing set: no model, rather than made-up limits.
    assert!(Models::new().model_info("llamacpp/x").is_none());
    assert!(m.model_info("groq/x").is_none());
    assert_eq!(m.model_info("llamacpp/tiny").unwrap().id, "llamacpp/tiny");
}

/// Serves `info` and records the requests that reach it.
#[derive(Clone, Default)]
struct Listed {
    info: Vec<ModelInfo>,
    sent: Arc<std::sync::Mutex<Vec<ModelRequest>>>,
}

impl Provider for Listed {
    fn stream(&self, req: ModelRequest, _: Abort) -> BoxStream<'static, StreamEvent> {
        self.sent.lock().unwrap().push(req);
        futures_util::stream::iter([StreamEvent::Done(Response::error(ErrorKind::Other, "x"))])
            .boxed()
    }
    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        self.info.iter().find(|m| m.id == model).cloned()
    }
    fn models(&self) -> futures_util::future::BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        let info = self.info.clone();
        Box::pin(async move { Ok(info) })
    }
}

#[tokio::test]
async fn models_lists_every_provider_under_its_name_with_set_limits_over_it() {
    let efforts = Reasoning::Efforts(vec![Effort::Low, Effort::High]);
    let gateway = Listed {
        info: vec![
            ModelInfo::new("anthropic/claude-x")
                .context_window(200_000)
                .max_output(64_000)
                .name("Claude X")
                .reasoning(efforts.clone()),
        ],
        ..Default::default()
    };
    let local = Listed {
        info: vec![
            ModelInfo::new("qwen")
                .context_window(8_192)
                .max_output(2_048),
        ],
        ..Default::default()
    };
    let m = Models::new()
        .with("openrouter", gateway.clone())
        .with("local", local)
        .with_override("local", ModelOverride::new().context_window(32_768));
    let all = m.models().await.unwrap();
    let ids: Vec<(&str, Option<u32>)> = all
        .iter()
        .map(|i| (i.id.as_str(), i.context_window))
        .collect();
    assert_eq!(
        ids,
        [
            ("openrouter/anthropic/claude-x", Some(200_000)),
            ("local/qwen", Some(32_768))
        ]
    );
    assert_eq!(all[0].name, "Claude X");
    assert_eq!(all[0].reasoning, efforts);
    assert_eq!(
        m.model_info("local/qwen").unwrap().context_window,
        Some(32_768)
    );

    // A level the model lacks never reaches the provider.
    let req = ModelRequest::new("openrouter/anthropic/claude-x", vec![]).reasoning(Effort::Off);
    let Some(StreamEvent::Done(r)) = m.stream(req, Abort::new()).next().await else {
        panic!("no response")
    };
    let StopReason::Error(e) = r.stop else {
        panic!("{:?}", r.stop)
    };
    assert_eq!(e.kind, ErrorKind::InvalidRequest);
    assert!(e.message.contains("low, high"), "{}", e.message);
    assert!(gateway.sent.lock().unwrap().is_empty());
    let req = ModelRequest::new("openrouter/anthropic/claude-x", vec![]).reasoning(Effort::High);
    m.stream(req, Abort::new()).next().await;
    assert_eq!(gateway.sent.lock().unwrap()[0].model, "anthropic/claude-x");
}

#[cfg(feature = "responses")]
mod responses {
    use super::*;
    use manifatura_providers::responses::{BearerFuture, Credentials, Responses};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Hands out `t0`, then `t1` after a refusal.
    #[derive(Clone, Default)]
    struct Rotating(Arc<AtomicUsize>);

    impl Credentials for Rotating {
        fn bearer(&self, refused: bool) -> BearerFuture<'_> {
            if refused {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            let n = self.0.load(Ordering::SeqCst);
            Box::pin(async move { Ok(format!("t{n}")) })
        }
    }

    #[tokio::test]
    async fn streams_reasoning_text_and_a_tool_call_after_a_refresh() {
        let d = |v: Value| format!("event: x\ndata: {v}\n\n");
        let chunks = vec![
            d(json!({"type":"response.reasoning_summary_text.delta","delta":"thinking"})),
            d(
                json!({"type":"response.output_item.done","item":{"type":"reasoning","encrypted_content":"ENC"}}),
            ),
            d(json!({"type":"response.output_text.delta","delta":"Reading."})),
            d(
                json!({"type":"response.output_item.added","item":{"type":"function_call","id":"fc1","call_id":"c1","name":"read","arguments":""}}),
            ),
            d(
                json!({"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"{\"path\":"}),
            ),
            d(
                json!({"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"\"a\"}"}),
            ),
            d(
                json!({"type":"response.completed","response":{"usage":{"input_tokens":12,"output_tokens":5}}}),
            ),
        ];
        let refused = Canned {
            status: 401,
            headers: vec![],
            chunks: vec!["{\"detail\":\"expired\"}".into()],
        };
        let (mock, url) = Mock::start(vec![refused, sse(chunks)]).await;
        let creds = Rotating::default();
        let p = Responses::new(format!("{url}/v1"))
            .credentials(creds.clone())
            .namespace("workspace", "Workspace tools");
        let (events, r) = collect(&p, request()).await;

        assert_eq!(r.stop, StopReason::ToolUse);
        assert!(events.contains(&StreamEvent::TextDelta("Reading.".into())));
        assert_eq!(
            r.message.content[0],
            Content::Thinking {
                text: "thinking".into(),
                native: Some(Native::new("ENC"))
            }
        );
        assert_eq!(
            r.message.content[2],
            Content::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                input: json!({"path": "a"})
            }
        );
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs[0]
                .0
                .to_ascii_lowercase()
                .contains("authorization: bearer t0")
        );
        assert!(
            reqs[1]
                .0
                .to_ascii_lowercase()
                .contains("authorization: bearer t1")
        );
        assert!(reqs[1].0.starts_with("POST /v1/responses"));
        assert_eq!(reqs[1].1["tools"][0]["type"], "namespace");
    }

    #[tokio::test]
    async fn each_message_keeps_its_phase_and_sends_it_back() {
        let d = |v: Value| format!("event: x\ndata: {v}\n\n");
        let chunks = vec![
            d(
                json!({"type":"response.output_item.added","item":{"type":"message","role":"assistant","phase":"commentary"}}),
            ),
            d(json!({"type":"response.output_text.delta","delta":"Checking."})),
            d(
                json!({"type":"response.output_item.added","item":{"type":"message","role":"assistant","phase":"final_answer"}}),
            ),
            d(json!({"type":"response.output_text.delta","delta":"Done."})),
            d(
                json!({"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":2}}}),
            ),
        ];
        let done = vec![d(
            json!({"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":0}}}),
        )];
        let (mock, url) = Mock::start(vec![sse(chunks), sse(done)]).await;
        let p = Responses::new(format!("{url}/v1"));
        let (events, r) = collect(&p, request()).await;
        // Each message's start is streamed with its phase, ahead of its text.
        let starts: Vec<&StreamEvent> = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::MessageStarted { .. }))
            .collect();
        assert_eq!(
            starts,
            [
                &StreamEvent::MessageStarted {
                    phase: Some(Phase::Commentary)
                },
                &StreamEvent::MessageStarted {
                    phase: Some(Phase::FinalAnswer)
                },
            ]
        );
        assert_eq!(
            r.message.content,
            [
                Content::Text {
                    text: "Checking.".into(),
                    phase: Some(Phase::Commentary)
                },
                Content::Text {
                    text: "Done.".into(),
                    phase: Some(Phase::FinalAnswer)
                },
            ]
        );
        // Sent back, each message carries its phase; one without a phase carries none.
        let mut req = request();
        req.messages.push(r.message);
        req.messages
            .push(Message::new(Role::Assistant, vec![Content::text("Old.")]));
        collect(&p, req).await;
        let input = mock.requests()[1].1["input"].clone();
        let n = input.as_array().unwrap().len();
        assert_eq!(input[n - 3]["phase"], "commentary");
        assert_eq!(input[n - 2]["phase"], "final_answer");
        assert!(input[n - 1].get("phase").is_none());
    }

    #[tokio::test]
    async fn streams_a_free_form_call_as_text_input() {
        let d = |v: Value| format!("event: x\ndata: {v}\n\n");
        let patch = "*** Begin Patch\n*** Add File: a.txt\n+hi\n*** End Patch";
        let chunks = vec![
            d(
                json!({"type":"response.output_item.added","item":{"type":"custom_tool_call","id":"ct1","call_id":"c1","name":"apply_patch","input":""}}),
            ),
            d(
                json!({"type":"response.custom_tool_call_input.delta","item_id":"ct1","delta":"*** Begin Patch\n"}),
            ),
            d(
                json!({"type":"response.output_item.done","item":{"type":"custom_tool_call","id":"ct1","call_id":"c1","name":"apply_patch","input":patch}}),
            ),
            d(
                json!({"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":2}}}),
            ),
        ];
        let (_mock, url) = Mock::start(vec![sse(chunks)]).await;
        let p = Responses::new(format!("{url}/v1")).key("k");
        let req = ModelRequest::new("m", vec![Message::user("add a.txt")])
            .tools(vec![ToolSpec::text("apply_patch", "Patch files.", None)]);
        let (events, r) = collect(&p, req).await;

        assert_eq!(r.stop, StopReason::ToolUse);
        assert!(events.contains(&StreamEvent::ToolCallStarted {
            id: "c1".into(),
            name: "apply_patch".into()
        }));
        assert_eq!(
            r.message.content[0],
            Content::ToolCall {
                id: "c1".into(),
                name: "apply_patch".into(),
                input: json!({ "input": patch })
            }
        );
    }

    #[tokio::test]
    async fn plan_usage_failure_mid_stream() {
        let d = |v: Value| format!("data: {v}\n\n");
        let chunks = vec![
            d(json!({"type":"response.output_text.delta","delta":"Hi"})),
            d(
                json!({"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"limit"}}}),
            ),
        ];
        let (_mock, url) = Mock::start(vec![sse(chunks)]).await;
        let p = Responses::new(format!("{url}/v1")).key("k");
        let (_, r) = collect(&p, request()).await;
        match r.stop {
            StopReason::Error(e) => assert_eq!(e.kind, ErrorKind::RateLimited),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn overloaded_mid_stream_is_a_server_error() {
        // Retried by `kit::retry`, as Anthropic's `overloaded_error` is; both shapes the API
        // sends it in.
        let d = |v: Value| format!("data: {v}\n\n");
        let overloaded = json!({"code":"server_is_overloaded","message":"Our servers are currently overloaded. Please try again later."});
        for failure in [
            json!({"type":"response.failed","response":{"error": overloaded}}),
            json!({"type":"error","error": overloaded}),
        ] {
            let chunks = vec![
                d(json!({"type":"response.output_text.delta","delta":"Hi"})),
                d(failure),
            ];
            let (_mock, url) = Mock::start(vec![sse(chunks)]).await;
            let p = Responses::new(format!("{url}/v1")).key("k");
            let (_, r) = collect(&p, request()).await;
            match r.stop {
                StopReason::Error(e) => {
                    assert_eq!(e.kind, ErrorKind::Server);
                    assert!(
                        e.message.starts_with("server_is_overloaded: "),
                        "{}",
                        e.message
                    );
                }
                other => panic!("{other:?}"),
            }
        }
    }
}

#[test]
fn a_registry_is_shared_and_changes_while_in_use() {
    let m = Models::new();
    let seen = m.clone();
    m.set("a", OpenAi::compatible("http://a"));
    m.set("b", OpenAi::compatible("http://b"));
    assert_eq!(seen.names(), ["a", "b"]);
    assert!(seen.knows("b/x"));
    assert!(m.remove("a"));
    assert!(!m.remove("a"));
    assert!(!seen.knows("a/x"));
    seen.set_default(Some("b/x".into()));
    assert_eq!(m.default_model().as_deref(), Some("b/x"));
}

#[test]
fn a_config_registers_a_provider_with_its_overrides() {
    let cfg: ProviderConfig = serde_json::from_value(json!({
        "api": "openai",
        "base_url": "http://gpu:8000/v1",
        "compat": { "effort": "omit" },
        "context_window": 32_768,
        "connect_timeout_ms": 15_000,
        "read_timeout_ms": 180_000,
        "models": { "qwen": { "name": "Qwen", "reasoning": { "efforts": ["low", "high"] } } }
    }))
    .unwrap();
    let m = Models::new();
    m.configure("gpu", &cfg).unwrap();
    let qwen = m.model_info("gpu/qwen").unwrap();
    assert_eq!(
        (qwen.name.as_str(), qwen.context_window, qwen.max_output),
        // No output limit was given, so none is made up.
        ("Qwen", Some(32_768), None)
    );
    assert_eq!(qwen.reasoning.levels(), [Effort::Low, Effort::High]);
    assert_eq!(
        m.model_info("gpu/other").unwrap().context_window,
        Some(32_768)
    );

    let mut bad = ProviderConfig::new(Api::OpenRouter);
    bad.api_key_env = Some("MANIFATURA_TEST_UNSET_KEY".into());
    let e = m.configure("or", &bad).unwrap_err();
    assert!(e.to_string().contains("MANIFATURA_TEST_UNSET_KEY"), "{e}");
}

fn json_body(v: Value) -> Canned {
    Canned {
        status: 200,
        headers: vec![("content-type", "application/json".into())],
        chunks: vec![v.to_string()],
    }
}

/// The assistant message a server gets back after streaming `deltas`, with `compat`.
async fn sent_back(deltas: &[Value], compat: Compat) -> (Message, Value) {
    let d = |v: Value| format!("data: {v}\n\n");
    let mut reply: Vec<String> = deltas
        .iter()
        .map(|delta| d(json!({ "choices": [{ "delta": delta }] })))
        .collect();
    reply.push(d(
        json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }),
    ));
    reply.push("data: [DONE]\n\n".into());
    let (mock, url) = Mock::start(vec![sse(reply.clone()), sse(reply)]).await;
    let server = OpenAi::compatible(url).compat(compat);
    let first = ModelRequest::new("m", vec![Message::user("hi")]);
    let (_, reply) = collect(&server, first).await;
    let message = reply.message;
    let next = vec![Message::user("hi"), message.clone(), Message::user("more")];
    collect(&server, ModelRequest::new("m", next)).await;
    let body = mock.requests()[1].1.clone();
    (message, body["messages"][1].clone())
}

#[tokio::test]
async fn reasoning_goes_back_as_it_was_received() {
    let as_received = || Compat::default().replay(ReasoningReplay::AsReceived);
    let call = json!({ "tool_calls": [{ "index": 0, "id": "c", "type": "function",
        "function": { "name": "ls", "arguments": "{}" } }] });
    for field in ["reasoning_content", "reasoning"] {
        let deltas = [
            json!({ field: "Let " }),
            json!({ field: "me look" }),
            call.clone(),
        ];
        let (_, sent) = sent_back(&deltas, as_received()).await;
        assert_eq!(sent[field], "Let me look");
        assert_eq!(sent["tool_calls"][0]["id"], "c");
        assert_eq!(sent.as_object().unwrap().len(), 4, "{sent}");

        let (_, sent) = sent_back(&deltas, Compat::default()).await;
        assert!(sent.get(field).is_none(), "{sent}");
    }

    // Structured details go back in place of the text.
    let details = json!([{ "type": "reasoning.text", "text": "hm", "index": 0 }]);
    let deltas = [
        json!({ "reasoning": "hm", "reasoning_details": details }),
        call.clone(),
    ];
    let (_, sent) = sent_back(&deltas, as_received()).await;
    assert_eq!(sent["reasoning_details"], details);
    assert!(sent.get("reasoning").is_none(), "{sent}");

    // An empty field beside the one with the text doesn't hide it.
    let deltas = [
        json!({ "reasoning_content": "", "reasoning": "hm" }),
        call.clone(),
    ];
    let (message, sent) = sent_back(&deltas, as_received()).await;
    assert!(matches!(&message.content[0], Content::Thinking { text, .. } if text == "hm"));
    assert_eq!(sent["reasoning"], "hm");

    // Reasoning around text is one field on one message.
    let deltas = [
        json!({ "reasoning": "one" }),
        json!({ "content": "text" }),
        json!({ "reasoning": "two" }),
        call,
    ];
    let (_, sent) = sent_back(&deltas, as_received()).await;
    assert_eq!(
        (&sent["reasoning"], &sent["content"]),
        (&json!("one\ntwo"), &json!("text"))
    );

    // No reasoning, nothing extra.
    let (_, sent) = sent_back(&[json!({ "content": "hello" })], as_received()).await;
    assert_eq!(sent, json!({ "role": "assistant", "content": "hello" }));
}

#[tokio::test]
async fn openrouter_lists_its_models_and_keeps_reasoning_details() {
    let listing = json!({ "data": [{
        "id": "anthropic/claude-x", "name": "Claude X", "context_length": 1_000_000,
        "top_provider": { "max_completion_tokens": 128_000 },
        "reasoning": { "supported_efforts": ["low", "high"], "mandatory": true }
    }] });
    let chunks = vec![
        format!(
            "data: {}\n\n",
            json!({ "choices": [{ "delta": { "reasoning": "Let me", "reasoning_details": [
                { "type": "reasoning.text", "text": "Let me", "index": 0 }] } }] })
        ),
        format!(
            "data: {}\n\n",
            json!({ "choices": [{ "delta": { "reasoning_details": [
                { "type": "reasoning.text", "signature": "sig", "index": 0 }] } }] })
        ),
        format!(
            "data: {}\n\n",
            json!({ "choices": [{ "delta": { "content": "Hi" }, "finish_reason": "stop" }] })
        ),
        format!(
            "data: {}\n\n",
            json!({ "choices": [], "service_tier": "default", "usage": { "prompt_tokens": 100,
                "completion_tokens": 5, "cost": 0.0012,
                "prompt_tokens_details": { "cached_tokens": 60, "cache_write_tokens": 30 } } })
        ),
        "data: [DONE]\n\n".to_string(),
    ];
    let (mock, url) = Mock::start(vec![json_body(listing), sse(chunks)]).await;
    let p = OpenAi::openrouter("or-key")
        .base_url(format!("{url}/api/v1"))
        .header("HTTP-Referer", "https://example.app");
    let m = Models::new().with("openrouter", p);

    let models = m.models().await.unwrap();
    assert_eq!(models[0].id, "openrouter/anthropic/claude-x");
    assert_eq!(models[0].max_output, Some(128_000));
    let info = m.model_info("openrouter/anthropic/claude-x").unwrap();
    assert_eq!(info.reasoning.levels(), [Effort::Low, Effort::High]);

    let req = ModelRequest::new("openrouter/anthropic/claude-x", vec![Message::user("hi")])
        .reasoning(Effort::High);
    let (events, r) = collect(&m, req).await;
    assert!(events.contains(&StreamEvent::ReasoningDelta("Let me".into())));
    let Content::Thinking { text, native } = &r.message.content[0] else {
        panic!("{:?}", r.message.content)
    };
    assert_eq!(text, "Let me");
    assert_eq!(
        native.as_ref().unwrap().data["reasoning_details"],
        json!([{ "type": "reasoning.text", "text": "Let me", "signature": "sig", "index": 0 }])
    );
    assert_eq!(
        (
            r.usage.input,
            r.usage.cache_read,
            r.usage.cache_write,
            r.usage.output
        ),
        (10, 60, 30, 5)
    );
    // What OpenRouter charged, exactly, and the tier it ran at.
    assert_eq!(r.usage.cost, Some(1_200_000_000));
    assert_eq!(r.usage.tier.as_deref(), Some("default"));

    let requests = mock.requests();
    assert!(requests[0].0.starts_with("GET /api/v1/models"));
    let head = requests[1].0.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer or-key"), "{head}");
    assert!(head.contains("http-referer: https://example.app"), "{head}");
    assert_eq!(requests[1].1["reasoning"], json!({ "effort": "high" }));
    assert_eq!(requests[1].1["model"], "anthropic/claude-x");
}

#[cfg(feature = "anthropic")]
mod anthropic {
    use super::*;
    use manifatura_providers::CacheTtl;
    use manifatura_providers::anthropic::{API_VERSION, Anthropic};

    /// An SSE event as the Messages API writes it.
    fn ev(v: Value) -> String {
        format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())
    }

    fn start(usage: Value) -> String {
        ev(
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"stop_reason":null,"usage":usage}}),
        )
    }

    fn block_start(index: u64, block: Value) -> String {
        ev(json!({"type":"content_block_start","index":index,"content_block":block}))
    }

    fn delta(index: u64, delta: Value) -> String {
        ev(json!({"type":"content_block_delta","index":index,"delta":delta}))
    }

    fn block_stop(index: u64) -> String {
        ev(json!({"type":"content_block_stop","index":index}))
    }

    fn end(reason: &str, output: u64) -> Vec<String> {
        vec![
            ev(
                json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"output_tokens":output}}),
            ),
            ev(json!({"type":"message_stop"})),
        ]
    }

    fn text_reply(text: &str) -> Vec<String> {
        let mut c = vec![
            start(json!({"input_tokens":1,"output_tokens":1})),
            block_start(0, json!({"type":"text","text":""})),
            delta(0, json!({"type":"text_delta","text":text})),
            block_stop(0),
        ];
        c.extend(end("end_turn", 1));
        c
    }

    fn error(status: u16, headers: Vec<(&'static str, String)>, ty: &str, msg: &str) -> Canned {
        Canned {
            status,
            headers,
            chunks: vec![
                json!({"type":"error","error":{"type":ty,"message":msg},"request_id":"req_1"})
                    .to_string(),
            ],
        }
    }

    fn error_kind(r: &Response) -> ErrorKind {
        match &r.stop {
            StopReason::Error(e) => e.kind,
            s => panic!("{s:?}"),
        }
    }

    #[tokio::test]
    async fn streams_text_and_reports_cache_usage() {
        let mut chunks = vec![
            start(
                json!({"input_tokens":12,"cache_creation_input_tokens":300,"cache_read_input_tokens":4000,"output_tokens":1,
                    "cache_creation":{"ephemeral_5m_input_tokens":200,"ephemeral_1h_input_tokens":100},
                    "speed":"fast","service_tier":"standard"}),
            ),
            block_start(0, json!({"type":"text","text":""})),
            ev(json!({"type":"ping"})),
            delta(0, json!({"type":"text_delta","text":"Hello"})),
            delta(0, json!({"type":"text_delta","text":", world."})),
            block_stop(0),
        ];
        chunks.extend(end("end_turn", 6));
        let (mock, url) = Mock::start(vec![sse(chunks)]).await;
        let p = Anthropic::new("sk-ant-test").base_url(format!("{url}/v1"));
        let (events, r) = collect(&p, request()).await;

        assert_eq!(
            events,
            [
                StreamEvent::TextDelta("Hello".into()),
                StreamEvent::TextDelta(", world.".into())
            ]
        );
        assert_eq!(r.stop, StopReason::Stop);
        assert_eq!(r.message.content, [Content::text("Hello, world.")]);
        assert_eq!(
            r.usage,
            Usage {
                input: 12,
                output: 6,
                cache_read: 4000,
                cache_write: 300,
                cache_write_long: 100,
                cost: None,
                tier: Some("fast".into()),
            }
        );

        let (head, body) = &mock.requests()[0];
        let head = head.to_ascii_lowercase();
        assert!(head.starts_with("post /v1/messages "));
        assert!(head.contains("x-api-key: sk-ant-test"));
        assert!(head.contains(&format!("anthropic-version: {API_VERSION}")));
        assert!(!head.contains("authorization"));
        assert_eq!(body["model"], "m");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], 100);
        assert!(body.get("thinking").is_none());
        let roles: Vec<&str> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
        let results = &body["messages"][2]["content"];
        assert_eq!(results[0]["type"], "tool_result");
        assert_eq!(results[0]["tool_use_id"], "t0");
        assert_eq!(results[0]["is_error"], true);
        assert_eq!(
            results[1]["text"],
            system_note_text("Tools now available: refund.")
        );
    }

    #[tokio::test]
    async fn streams_a_tool_call_from_json_fragments() {
        let mut chunks = vec![
            start(json!({"input_tokens":5,"output_tokens":1})),
            block_start(0, json!({"type":"text","text":""})),
            delta(0, json!({"type":"text_delta","text":"Looking."})),
            block_stop(0),
            block_start(
                1,
                json!({"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}),
            ),
            delta(1, json!({"type":"input_json_delta","partial_json":""})),
            delta(
                1,
                json!({"type":"input_json_delta","partial_json":"{\"id\":"}),
            ),
            delta(1, json!({"type":"input_json_delta","partial_json":" \"4"})),
            delta(1, json!({"type":"input_json_delta","partial_json":"2\"}"})),
            block_stop(1),
        ];
        chunks.extend(end("tool_use", 20));
        let (_mock, url) = Mock::start(vec![sse(chunks)]).await;
        let p = Anthropic::new("k").base_url(format!("{url}/v1"));
        let (events, r) = collect(&p, request()).await;

        assert!(events.contains(&StreamEvent::ToolCallStarted {
            id: "toolu_1".into(),
            name: "lookup".into()
        }));
        assert_eq!(r.stop, StopReason::ToolUse);
        assert_eq!(
            r.message.content,
            [
                Content::text("Looking."),
                Content::ToolCall {
                    id: "toolu_1".into(),
                    name: "lookup".into(),
                    input: json!({"id": "42"})
                }
            ]
        );
    }

    #[tokio::test]
    async fn thinking_comes_back_with_its_signature() {
        let mut chunks = vec![
            start(json!({"input_tokens":5,"output_tokens":1})),
            block_start(0, json!({"type":"thinking","thinking":"","signature":""})),
            delta(0, json!({"type":"thinking_delta","thinking":"Check the "})),
            delta(0, json!({"type":"thinking_delta","thinking":"records."})),
            delta(0, json!({"type":"signature_delta","signature":"EqQBsig"})),
            block_stop(0),
            block_start(1, json!({"type":"redacted_thinking","data":"EmwKAhgB"})),
            block_stop(1),
            block_start(
                2,
                json!({"type":"tool_use","id":"toolu_2","name":"lookup","input":{}}),
            ),
            delta(
                2,
                json!({"type":"input_json_delta","partial_json":"{\"id\":\"7\"}"}),
            ),
            block_stop(2),
        ];
        chunks.extend(end("tool_use", 30));
        let (mock, url) = Mock::start(vec![sse(chunks), sse(text_reply("Found."))]).await;
        let p = Anthropic::new("k").base_url(format!("{url}/v1"));
        let req = request().reasoning(Effort::High);
        let (events, r) = collect(&p, req.clone()).await;

        assert!(events.contains(&StreamEvent::ReasoningDelta("Check the ".into())));
        assert_eq!(
            r.message.content[0],
            Content::Thinking {
                text: "Check the records.".into(),
                native: Some(Native::new("EqQBsig"))
            }
        );
        assert!(matches!(
            &r.message.content[1],
            Content::Thinking { text, native: Some(n) }
                if text.is_empty() && n.data["redacted_thinking"].is_string()
        ));
        let body = &mock.requests()[0].1;
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert_eq!(body["output_config"]["effort"], "high");

        // The tool-use turn goes back with its thinking unchanged, ahead of the call.
        let mut req = req;
        req.messages.push(r.message);
        req.messages.push(Message::new(
            Role::Tool,
            vec![Content::ToolResult {
                call_id: "toolu_2".into(),
                output: "ok".into(),
                is_error: false,
                media: vec![],
            }],
        ));
        let (_, r) = collect(&p, req).await;
        assert_eq!(r.message.text(), "Found.");
        let body = &mock.requests()[1].1;
        let msgs = body["messages"].as_array().unwrap();
        let turn = &msgs[msgs.len() - 2]["content"];
        assert_eq!(
            turn[0],
            json!({"type": "thinking", "thinking": "Check the records.", "signature": "EqQBsig"})
        );
        assert_eq!(
            turn[1],
            json!({"type": "redacted_thinking", "data": "EmwKAhgB"})
        );
        assert_eq!(turn[2]["type"], "tool_use");
        assert_eq!(turn[2]["input"], json!({"id": "7"}));
    }

    #[tokio::test]
    async fn marks_cache_breakpoints_only_when_asked_with_the_ttl_given() {
        let (mock, url) = Mock::start(vec![
            sse(text_reply("a")),
            sse(text_reply("b")),
            sse(text_reply("c")),
        ])
        .await;
        let mut req = request();
        req.tools.push(ToolSpec::new(
            "refund",
            "Refund.",
            json!({"type": "object"}),
        ));
        let p = Anthropic::new("k").base_url(format!("{url}/v1"));
        collect(&p.clone().cache(true), req.clone()).await;
        collect(&p, req.clone()).await;
        collect(&p.cache(true).cache_ttl(CacheTtl::OneHour), req).await;

        let eph = json!({"type": "ephemeral"});
        let body = &mock.requests()[0].1;
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(body["tools"][1]["cache_control"], eph);
        assert_eq!(body["system"][0]["text"], "Be brief.");
        assert_eq!(body["system"][0]["cache_control"], eph);
        let msgs = body["messages"].as_array().unwrap();
        let last = msgs.last().unwrap()["content"].as_array().unwrap();
        let [.., result, note] = last.as_slice() else {
            panic!("the request ends with a result and a note")
        };
        assert_eq!(result["cache_control"], eph);
        assert!(note.get("cache_control").is_none());
        assert_eq!(
            body.to_string().matches("cache_control").count(),
            3,
            "the last tool, the system prompt and what comes before the note"
        );

        // Not asked for: no markers.
        let body = &mock.requests()[1].1;
        assert!(!body.to_string().contains("cache_control"));

        let body = &mock.requests()[2].1;
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[tokio::test]
    async fn errors_map_to_their_kinds() {
        // Providers send once; the wait is the app's to honour.
        let never = vec![("retry-after", "120".to_string())];
        let (mock, url) = Mock::start(vec![
            error(401, vec![], "authentication_error", "invalid x-api-key"),
            error(429, never.clone(), "rate_limit_error", "Rate limited"),
            error(529, never, "overloaded_error", "Overloaded"),
            error(
                400,
                vec![],
                "invalid_request_error",
                "prompt is too long: 1000001 tokens > 1000000 maximum",
            ),
            error(
                400,
                vec![],
                "invalid_request_error",
                "messages: roles must alternate",
            ),
            sse(vec![
                start(json!({"input_tokens":1,"output_tokens":1})),
                block_start(0, json!({"type":"text","text":""})),
                delta(0, json!({"type":"text_delta","text":"Par"})),
                ev(
                    json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
                ),
            ]),
        ])
        .await;
        let p = Anthropic::new("k").base_url(format!("{url}/v1"));
        let mut kinds = Vec::new();
        for _ in 0..5 {
            kinds.push(error_kind(&collect(&p, request()).await.1));
        }
        assert_eq!(
            kinds,
            [
                ErrorKind::Auth,
                ErrorKind::RateLimited,
                ErrorKind::Server,
                ErrorKind::ContextOverflow,
                ErrorKind::InvalidRequest
            ]
        );
        assert_eq!(mock.requests().len(), 5, "none was retried");

        let (_, r) = collect(&p, request()).await;
        assert_eq!(error_kind(&r), ErrorKind::Server);
        assert_eq!(r.message.text(), "Par", "what arrived is kept");
    }

    #[tokio::test]
    async fn refusal_is_an_error() {
        let chunks = vec![
            start(json!({"input_tokens":1,"output_tokens":1})),
            ev(
                json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber","explanation":null}},"usage":{"output_tokens":1}}),
            ),
            ev(json!({"type":"message_stop"})),
        ];
        let (_mock, url) = Mock::start(vec![sse(chunks)]).await;
        let p = Anthropic::new("k").base_url(format!("{url}/v1"));
        let (_, r) = collect(&p, request()).await;
        match r.stop {
            StopReason::Error(e) => {
                assert_eq!(e.kind, ErrorKind::Other);
                assert!(e.message.contains("cyber"));
            }
            s => panic!("{s:?}"),
        }
    }

    #[tokio::test]
    async fn output_that_never_matched_its_schema_is_an_error() {
        let chunks = vec![
            start(json!({"input_tokens":1,"output_tokens":1})),
            block_start(0, json!({"type":"text","text":""})),
            // Valid JSON, so parsing it wouldn't tell.
            delta(0, json!({"type":"text_delta","text":"{}"})),
            ev(json!({"type":"content_block_stop","index":0})),
            ev(
                json!({"type":"message_delta","delta":{"stop_reason":"schema_enforcement_failed","stop_details":null},"usage":{"output_tokens":7}}),
            ),
            ev(json!({"type":"message_stop"})),
        ];
        let (_mock, url) = Mock::start(vec![sse(chunks)]).await;
        let p = Anthropic::new("k").base_url(format!("{url}/v1"));
        let (_, r) = collect(&p, request()).await;
        assert_eq!(error_kind(&r), ErrorKind::Other);
        assert_eq!(r.usage.output, 7, "a failed reply is still billed");
    }

    #[tokio::test]
    async fn a_read_timeout_the_app_set_ends_a_stalled_stream() {
        let chunks = vec![
            start(json!({"input_tokens":1,"output_tokens":1})),
            block_start(0, json!({"type":"text","text":""})),
            delta(0, json!({"type":"text_delta","text":"Partial"})),
            HOLD.into(),
        ];
        let (_mock, url) = Mock::start(vec![sse(chunks)]).await;
        let p = Anthropic::new("k")
            .base_url(format!("{url}/v1"))
            .read_timeout(std::time::Duration::from_millis(200));
        let (_, r) =
            tokio::time::timeout(std::time::Duration::from_secs(5), collect(&p, request()))
                .await
                .expect("the read timeout ends the call");
        assert!(
            matches!(&r.stop, StopReason::Error(e) if e.kind == ErrorKind::Network),
            "{:?}",
            r.stop
        );
        assert_eq!(r.message.text(), "Partial");
    }

    #[tokio::test]
    async fn abort_ends_the_stream_keeping_what_arrived() {
        let chunks = vec![
            start(json!({"input_tokens":1,"output_tokens":1})),
            block_start(0, json!({"type":"text","text":""})),
            delta(0, json!({"type":"text_delta","text":"Partial"})),
            HOLD.into(),
            delta(0, json!({"type":"text_delta","text":" never"})),
        ];
        let (_mock, url) = Mock::start(vec![sse(chunks)]).await;
        let p = Anthropic::new("k").base_url(format!("{url}/v1"));
        let abort = Abort::new();
        let mut s = p.stream(request(), abort.clone());
        assert_eq!(
            s.next().await,
            Some(StreamEvent::TextDelta("Partial".into()))
        );
        abort.abort();
        let done = tokio::time::timeout(std::time::Duration::from_secs(5), s.next())
            .await
            .expect("the stream ends soon after the abort");
        match done {
            Some(StreamEvent::Done(r)) => {
                assert_eq!(r.stop, StopReason::Aborted);
                assert_eq!(r.message.text(), "Partial");
            }
            e => panic!("{e:?}"),
        }
    }

    #[tokio::test]
    async fn without_max_tokens_it_asks_for_the_models_limit_or_fails_before_sending() {
        let mut chunks = vec![start(json!({"input_tokens": 1, "output_tokens": 0}))];
        chunks.extend(end("end_turn", 1));
        let (mock, url) = Mock::start(vec![sse(chunks)]).await;
        let p = Anthropic::new("k").base_url(format!("{url}/v1"));

        let mut known = request();
        known.model = "claude-opus-5-5".into();
        known.max_tokens = None;
        collect(&p, known).await;
        assert_eq!(mock.requests()[0].1["max_tokens"], 128_000);

        let mut unknown = request();
        unknown.model = "claude-next".into();
        unknown.max_tokens = None;
        let (_, r) = collect(&p, unknown).await;
        assert!(
            matches!(&r.stop, StopReason::Error(e) if e.kind == ErrorKind::InvalidRequest && e.message.contains("max_tokens")),
            "{:?}",
            r.stop
        );
        assert_eq!(mock.requests().len(), 1, "nothing was sent");
    }

    #[test]
    fn models_know_claude_limits() {
        let m = Models::new().with("anthropic", Anthropic::new("k"));
        let opus = m.model_info("anthropic/claude-opus-5-5").unwrap();
        assert_eq!(
            (opus.context_window, opus.max_output),
            (Some(1_000_000), Some(128_000))
        );
        assert!(!opus.reasoning.accepts(Effort::Off));
        assert_eq!(
            m.model_info("anthropic/claude-haiku-4-5")
                .unwrap()
                .context_window,
            Some(200_000)
        );
        assert!(m.model_info("anthropic/unknown").is_none());
    }

    #[tokio::test]
    async fn a_mid_session_effort_change_sends_the_beta() {
        let (mock, url) = Mock::start(vec![sse(text_reply("ok")), sse(text_reply("ok"))]).await;
        let p = Anthropic::new("k").base_url(format!("{url}/v1"));
        let req = |messages| ModelRequest::new("claude-opus-5-5", messages).reasoning(Effort::Low);
        collect(&p, req(vec![Message::user("hi")])).await;
        let change = Message::new(
            Role::System,
            vec![Content::EffortChange {
                from: Some(Effort::High),
                to: Some(Effort::Low),
            }],
        );
        collect(
            &p,
            req(vec![
                Message::user("hi"),
                Message::assistant("ok"),
                change,
                Message::user("again"),
            ]),
        )
        .await;

        let requests = mock.requests();
        let beta = |i: usize| {
            requests[i]
                .0
                .to_ascii_lowercase()
                .contains("anthropic-beta:")
        };
        assert!(!beta(0), "no beta without a change");
        assert!(
            requests[1]
                .0
                .contains("mid-conversation-output-config-2026-07-01")
        );
        assert_eq!(
            requests[1].1["messages"][2]["output_config"]["effort"],
            "low"
        );
    }
}
