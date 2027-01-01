//! OpenAI's Responses API (`POST {base}/responses`), streamed and stateless: every request
//! carries the whole conversation, with `store: false`.
//!
//! Every request of one conversation carries the same cache key, derived from what starts it
//! (the model, the system prompt and the first message): in `prompt_cache_key`, and in the
//! `session_id` and `conversation_id` headers, which a ChatGPT sign-in routes its prompt cache
//! by. Without them, that route gives each call a cache of its own and nothing is reused.
//!
//! The system prompt goes as a `developer` message at the start of the input, where every model
//! caches it.
//!
//! The bearer token comes from [`Credentials`], so a sign-in that refreshes its tokens (such as
//! `manifatura-auth`) plugs in without this crate knowing how it signs in.
//!
//! ```no_run
//! use manifatura_providers::responses::Responses;
//!
//! let provider = Responses::new("https://api.openai.com/v1").key("sk-…");
//! ```

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use futures_util::stream::BoxStream;
use manifatura_core::{
    Abort, Content, ErrorKind, Grammar, MediaSource, Message, ModelRequest, OutputFormat, Phase,
    Provider, ProviderError, Response, Role, StopReason, StreamEvent, TEXT_INPUT, ToolFormat,
    ToolSpec, system_note_text,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acc::{Acc, Block};
use crate::cache::{CacheMarkers, trailing_notes};
use crate::http::{self, SendError};
use crate::sse::{self, ReadEnd};

pub use crate::credentials::{BearerFuture, Credentials};

/// A fixed API key.
struct Key(String);

impl Credentials for Key {
    fn bearer(&self, _refused: bool) -> BearerFuture<'_> {
        let k = self.0.clone();
        Box::pin(async move { Ok(k) })
    }
}

/// A provider for the Responses API.
#[derive(Clone)]
pub struct Responses {
    base: String,
    credentials: Option<Arc<dyn Credentials>>,
    namespace: Option<(String, String)>,
    max_output_tokens: bool,
    cache_breakpoints: CacheMarkers,
    reasoning_summary: Option<ReasoningSummary>,
    headers: Vec<(String, String)>,
    http: http::Http,
}

/// Leaves the credentials out.
impl std::fmt::Debug for Responses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Responses")
            .field("base", &self.base)
            .field("namespace", &self.namespace)
            .field("max_output_tokens", &self.max_output_tokens)
            .finish_non_exhaustive()
    }
}

/// How much of its reasoning the model summarises (`reasoning.summary`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReasoningSummary {
    /// As much as the model sees fit.
    Auto,
    /// A short summary.
    Concise,
    /// A longer one.
    Detailed,
}

impl ReasoningSummary {
    /// The API's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Concise => "concise",
            Self::Detailed => "detailed",
        }
    }
}

impl Responses {
    /// The API at `base_url`, e.g. `https://api.openai.com/v1`, without authentication.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base: base_url.into().trim_end_matches('/').to_string(),
            credentials: None,
            namespace: None,
            max_output_tokens: true,
            cache_breakpoints: CacheMarkers::None,
            reasoning_summary: None,
            headers: Vec::new(),
            http: http::Http::default(),
        }
    }

    /// Sends `api_key` as the bearer token.
    pub fn key(self, api_key: impl Into<String>) -> Self {
        self.credentials(Key(api_key.into()))
    }

    /// Takes the bearer token from `credentials` before each request.
    pub fn credentials(mut self, credentials: impl Credentials + 'static) -> Self {
        self.credentials = Some(Arc::new(credentials));
        self
    }

    /// Offers the tools grouped in one namespace instead of at the top level, for routes that
    /// accept function tools only that way.
    pub fn namespace(mut self, name: impl Into<String>, description: impl Into<String>) -> Self {
        self.namespace = Some((name.into(), description.into()));
        self
    }

    /// Whether to send `max_output_tokens` (default `true`); some routes reject it.
    pub fn max_output_tokens(mut self, send: bool) -> Self {
        self.max_output_tokens = send;
        self
    }

    /// Which models' requests mark where the lasting part of the conversation ends
    /// (`prompt_cache_breakpoint`), when they end with system notes. None by default: GPT-5.6
    /// and later take the mark, and earlier models refuse the request.
    ///
    /// Those models cache a request up to its last user message or tool result, and a note goes
    /// as a user message. Without the mark, a note that is in one request and not in the next
    /// keeps the next one from reading the conversation from the cache.
    ///
    /// ```
    /// use manifatura_providers::{CacheMarkers, Responses};
    ///
    /// let provider = Responses::new("https://api.openai.com/v1")
    ///     .cache_breakpoints(CacheMarkers::ForModels(vec!["gpt-5.6".into(), "gpt-6".into()]));
    /// ```
    pub fn cache_breakpoints(mut self, models: CacheMarkers) -> Self {
        self.cache_breakpoints = models;
        self
    }

    /// Asks the model for summaries of its reasoning, which arrive as reasoning deltas. Unset,
    /// none is asked for, and the model sends only what it sends without one.
    pub fn reasoning_summary(mut self, summary: ReasoningSummary) -> Self {
        self.reasoning_summary = Some(summary);
        self
    }

    /// How long to wait for a connection to the server. Unset, there is no limit.
    pub fn connect_timeout(mut self, wait: std::time::Duration) -> Self {
        self.http.connect_timeout(wait);
        self
    }

    /// How long to wait for each read of a response, so a stream that stalls fails while a
    /// long one that keeps arriving doesn't. Unset, there is no limit: a stalled call waits
    /// until it is aborted.
    pub fn read_timeout(mut self, wait: std::time::Duration) -> Self {
        self.http.read_timeout(wait);
        self
    }

    /// Adds a header to every request.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// The base URL.
    pub fn base_url(&self) -> &str {
        &self.base
    }
}

impl Provider for Responses {
    fn stream(&self, req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        let this = self.clone();
        http::spawn_stream(abort, move |tx, abort| this.run(req, abort, tx))
    }
}

/// The cache key of the conversation that starts with `first`, shaped as a UUID: the same for
/// every call of the conversation, different for another. A new build may derive another key,
/// which costs one cache miss.
fn cache_key(model: &str, system: &str, first: &Value) -> String {
    let half = |seed: u8| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (seed, model, system, first.to_string()).hash(&mut h);
        h.finish()
    };
    let (a, b) = (half(0), half(1));
    let n = (u128::from(a) << 64) | u128::from(b);
    // Version 4 and the RFC 4122 variant, so it reads as any other UUID.
    let n = (n & !(0xf << 76) | (0x4 << 76)) & !(0x3 << 62) | (0x2 << 62);
    let x = format!("{n:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &x[..8],
        &x[8..12],
        &x[12..16],
        &x[16..20],
        &x[20..]
    )
}

fn tool_json(t: &ToolSpec) -> Value {
    json!({ "type": "function", "name": t.name, "description": t.description,
        "parameters": t.input_schema, "strict": false })
}

/// A free-form tool: the model writes its input as text, following the grammar if there is
/// one.
fn custom_tool_json(t: &ToolSpec, grammar: Option<&Grammar>) -> Value {
    let format = match grammar {
        Some(g) => {
            json!({ "type": "grammar", "syntax": g.syntax.as_str(), "definition": g.definition })
        }
        None => json!({ "type": "text" }),
    };
    json!({ "type": "custom", "name": t.name, "description": t.description, "format": format })
}

/// The text of a free-form call's input, which reaches the loop as `{"input": text}`.
fn text_of(input: &Value) -> String {
    match input {
        Value::String(s) => s.clone(),
        v => match &v[TEXT_INPUT] {
            Value::String(s) => s.clone(),
            _ => v.to_string(),
        },
    }
}

impl Responses {
    /// The request body for `req`.
    pub(crate) fn body(&self, req: &ModelRequest) -> Result<Value, ProviderError> {
        let ns = self.namespace.as_ref().map(|(n, _)| n.as_str());
        let text_tools: HashSet<&str> = req
            .tools
            .iter()
            .filter(|t| t.format.is_text())
            .map(|t| t.name.as_str())
            .collect();
        let mut replay = Replay {
            namespace: ns,
            text_tools,
            custom_calls: HashSet::new(),
        };
        let mut input = Vec::new();
        let notes = trailing_notes(&req.messages);
        let (lasting, notes) = req.messages.split_at(req.messages.len() - notes.len());
        for m in lasting {
            replay.push(&mut input, m)?;
        }
        if self.cache_breakpoints.applies(&req.model) && !notes.is_empty() {
            mark_cache(&mut input);
        }
        for m in notes {
            replay.push(&mut input, m)?;
        }
        let first = input.first().cloned();
        if !req.system.is_empty() {
            // Not `instructions`: from GPT-6.2 on, the API puts those after the conversation and
            // never caches them.
            let system = json!([{ "type": "input_text", "text": req.system }]);
            input.insert(
                0,
                json!({ "type": "message", "role": "developer", "content": system }),
            );
        }
        let mut b = json!({
            "model": req.model,
            "input": input,
            "store": false,
            "stream": true,
            "include": ["reasoning.encrypted_content"],
        });
        if let Some(first) = &first {
            b["prompt_cache_key"] = json!(cache_key(&req.model, &req.system, first));
        }
        if !req.tools.is_empty() {
            let mut functions = Vec::new();
            let mut custom = Vec::new();
            for t in &req.tools {
                match &t.format {
                    ToolFormat::Text { grammar } => {
                        custom.push(custom_tool_json(t, grammar.as_ref()))
                    }
                    _ => functions.push(tool_json(t)),
                }
            }
            // Free-form tools stay at the top level, beside the namespace.
            let mut tools = match &self.namespace {
                Some((name, description)) if !functions.is_empty() => vec![json!({
                    "type": "namespace", "name": name, "description": description, "tools": functions
                })],
                _ => functions,
            };
            tools.extend(custom);
            b["tools"] = Value::Array(tools);
            b["tool_choice"] = json!(req.tool_choice.as_str());
        }
        // Only what was asked for: no effort is the model's default, no summary is none.
        if let Some(e) = req.reasoning {
            b["reasoning"]["effort"] = json!(e.as_str());
        }
        if let Some(s) = self.reasoning_summary {
            b["reasoning"]["summary"] = json!(s.as_str());
        }
        if self.max_output_tokens
            && let Some(n) = req.max_tokens
        {
            b["max_output_tokens"] = json!(n);
        }
        if let Some(output) = &req.output {
            b["text"]["format"] = match output {
                OutputFormat::JsonObject => json!({ "type": "json_object" }),
                OutputFormat::JsonSchema {
                    name,
                    schema,
                    strict,
                } => {
                    let enforced = strict.then(|| crate::schema::strict(schema)).flatten();
                    json!({
                        "type": "json_schema",
                        "name": name,
                        "strict": enforced.is_some(),
                        "schema": enforced.as_ref().unwrap_or(schema),
                    })
                }
                _ => {
                    return Err(ProviderError::new(
                        ErrorKind::InvalidRequest,
                        "unsupported OutputFormat variant",
                    ));
                }
            };
        }
        Ok(b)
    }
}

/// Marks the last user content or tool result as the end of a prompt to cache.
fn mark_cache(input: &mut [Value]) {
    let part = input.iter_mut().rev().find_map(|item| {
        let output = item["type"]
            .as_str()
            .is_some_and(|t| t.ends_with("_call_output"));
        if output {
            // Only a part of an output takes the mark, not a plain string.
            let text = item["output"].take();
            item["output"] = json!([{ "type": "input_text", "text": text }]);
        }
        let content = item.get_mut(if output { "output" } else { "content" })?;
        let last = content.as_array_mut()?.last_mut()?;
        let takes_it = ["input_text", "input_image", "input_file"];
        let kind = last["type"].as_str()?;
        takes_it.contains(&kind).then_some(last)
    });
    if let Some(part) = part {
        part["prompt_cache_breakpoint"] = json!({ "mode": "explicit" });
    }
}

/// Turns the conversation into input items, remembering which calls were free-form so their
/// results go back as `custom_tool_call_output`.
struct Replay<'a> {
    namespace: Option<&'a str>,
    /// The tools offered as free-form in this request.
    text_tools: HashSet<&'a str>,
    /// The ids of calls replayed as `custom_tool_call`.
    custom_calls: HashSet<String>,
}

impl Replay<'_> {
    fn push(&mut self, out: &mut Vec<Value>, m: &Message) -> Result<(), ProviderError> {
        match m.role {
            Role::Tool => {
                for c in &m.content {
                    // The API has no error mark on a tool result: the output goes as it is, and
                    // an app that wants the model to read a failure as one words it in a hook.
                    if let Content::ToolResult {
                        call_id,
                        output,
                        media,
                        ..
                    } = c
                    {
                        let output = if media.is_empty() {
                            json!(output)
                        } else {
                            let mut parts = vec![json!({ "type": "input_text", "text": output })];
                            for m in media {
                                parts.push(responses_media_part(&m.media_type, &m.source)?);
                            }
                            json!(parts)
                        };
                        let kind = if self.custom_calls.contains(call_id) {
                            "custom_tool_call_output"
                        } else {
                            "function_call_output"
                        };
                        out.push(json!({ "type": kind, "call_id": call_id, "output": output }));
                    }
                }
            }
            Role::Assistant => {
                for c in &m.content {
                    match c {
                        // Reasoning goes back only as the encrypted item the API gave us.
                        Content::Thinking {
                            text,
                            native: Some(native),
                        } if native.as_str().is_some() => {
                            let enc = native.as_str().unwrap_or_default();
                            let summary: Vec<Value> = if text.is_empty() {
                                Vec::new()
                            } else {
                                vec![json!({ "type": "summary_text", "text": text })]
                            };
                            out.push(json!({ "type": "reasoning", "summary": summary, "encrypted_content": enc }));
                        }
                        Content::Text { text, phase } if !text.is_empty() => {
                            let mut item = json!({
                                "type": "message", "role": "assistant",
                                "content": [{ "type": "output_text", "text": text }]
                            });
                            // The models that give a phase need it back.
                            if let Some(phase) = phase {
                                item["phase"] = json!(phase);
                            }
                            out.push(item);
                        }
                        Content::ToolCall { id, name, input }
                            if self.text_tools.contains(name.as_str()) =>
                        {
                            self.custom_calls.insert(id.clone());
                            out.push(json!({
                                "type": "custom_tool_call", "call_id": id, "name": name,
                                "input": text_of(input)
                            }));
                        }
                        Content::ToolCall { id, name, input } => {
                            let mut item = json!({
                                "type": "function_call", "call_id": id, "name": name,
                                "arguments": input.to_string()
                            });
                            if let Some(ns) = self.namespace {
                                item["namespace"] = json!(ns);
                            }
                            out.push(item);
                        }
                        _ => {}
                    }
                }
            }
            Role::User | Role::System => {
                // System notes go as user text: some routes reject system-role items.
                let mut parts = Vec::new();
                for c in &m.content {
                    match c {
                        Content::Text { text, .. } if m.role == Role::System => {
                            parts.push(
                                json!({ "type": "input_text", "text": system_note_text(text) }),
                            );
                        }
                        Content::Text { text, .. } => {
                            parts.push(json!({ "type": "input_text", "text": text }));
                        }
                        Content::Media { media_type, source } => {
                            parts.push(responses_media_part(media_type, source)?);
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    out.push(json!({ "type": "message", "role": "user", "content": parts }));
                }
            }
        }
        Ok(())
    }
}

fn responses_media_part(media_type: &str, source: &MediaSource) -> Result<Value, ProviderError> {
    if media_type.starts_with("image/") {
        let url = match source {
            MediaSource::Base64(data) => format!("data:{media_type};base64,{data}"),
            MediaSource::Url(url) => url.clone(),
            _ => {
                return Err(ProviderError::new(
                    ErrorKind::InvalidRequest,
                    "unsupported MediaSource variant",
                ));
            }
        };
        return Ok(json!({ "type": "input_image", "image_url": url }));
    }
    if media_type == "application/pdf" {
        return match source {
            MediaSource::Base64(data) => Ok(json!({
                "type": "input_file",
                "file_data": format!("data:{media_type};base64,{data}")
            })),
            MediaSource::Url(url) => Ok(json!({
                "type": "input_file",
                "file_url": url
            })),
            _ => Err(ProviderError::new(
                ErrorKind::InvalidRequest,
                "unsupported MediaSource variant",
            )),
        };
    }
    Err(ProviderError::new(
        ErrorKind::InvalidRequest,
        format!("OpenAI Responses API does not support media type `{media_type}`"),
    ))
}

/// A message item's `phase`, when it has one this crate knows.
fn phase_of(v: &Value) -> Option<Phase> {
    serde_json::from_value(v.clone()).ok()
}

/// The kind of a failure the API reports by code.
fn kind_of(code: &str) -> ErrorKind {
    match code {
        "context_length_exceeded" => ErrorKind::ContextOverflow,
        "rate_limit_exceeded"
        | "usage_limit_reached"
        | "subscription_sharing_usage_limit_exceeded" => ErrorKind::RateLimited,
        "subscription_sharing_invalid_user"
        | "subscription_sharing_user_not_eligible"
        | "subscription_sharing_route_not_supported" => ErrorKind::Auth,
        "subscription_sharing_usage_unavailable" | "server_error" | "server_is_overloaded" => {
            ErrorKind::Server
        }
        "subscription_sharing_unsupported_capability" | "invalid_request_error" => {
            ErrorKind::InvalidRequest
        }
        _ => ErrorKind::Other,
    }
}

impl Responses {
    async fn run(self, req: ModelRequest, abort: Abort, tx: mpsc::Sender<StreamEvent>) {
        let (body, key) = match self.body(&req) {
            Ok(b) => {
                let key = b["prompt_cache_key"].as_str().map(str::to_owned);
                (b.to_string(), key)
            }
            Err(e) => return http::finish(&tx, Response::failed(e)).await,
        };
        let url = format!("{}/responses", self.base);
        let mut refused = false;
        let resp = loop {
            let token = match &self.credentials {
                Some(c) => match c.bearer(refused).await {
                    Ok(t) => Some(t),
                    Err(e) => return http::finish(&tx, Response::failed(e)).await,
                },
                None => None,
            };
            let client = self.http.client();
            let sent = http::send(
                || {
                    let mut r = client
                        .post(&url)
                        .header("content-type", "application/json")
                        .header("accept", "text/event-stream")
                        .body(body.clone());
                    if let Some(key) = &key {
                        r = r.header("session_id", key).header("conversation_id", key);
                    }
                    for (k, v) in &self.headers {
                        r = r.header(k, v);
                    }
                    if let Some(t) = &token {
                        r = r.bearer_auth(t);
                    }
                    r
                },
                &abort,
            )
            .await;
            match sent {
                Ok(r) => break r,
                // A refused token: ask for a fresh one once.
                Err(SendError::Failed(e))
                    if e.kind == ErrorKind::Auth
                        && !refused
                        && self.credentials.is_some()
                        && e.message.starts_with("HTTP 401") =>
                {
                    refused = true
                }
                Err(SendError::Aborted) => {
                    return http::finish(&tx, Acc::default().finish(Some(StopReason::Aborted)))
                        .await;
                }
                Err(SendError::Failed(e)) => {
                    return http::finish(&tx, Response::failed(e)).await;
                }
            }
        };

        let mut acc = Acc::default();
        // Output item id to block index, for argument deltas.
        let mut items: HashMap<String, usize> = HashMap::new();
        let mut failure = None;
        let end = sse::read(resp, &abort, &tx, |e, deltas| {
            let Ok(v) = serde_json::from_str::<Value>(&e.data) else {
                return true;
            };
            let ty = v["type"].as_str().unwrap_or_default().to_string();
            match ty.as_str() {
                "response.output_text.delta" => {
                    if let Some(t) = v["delta"].as_str().filter(|t| !t.is_empty()) {
                        acc.text(t);
                        deltas.push(StreamEvent::TextDelta(t.to_string()));
                    }
                }
                "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                    if let Some(t) = v["delta"].as_str().filter(|t| !t.is_empty()) {
                        acc.thinking(t);
                        deltas.push(StreamEvent::ReasoningDelta(t.to_string()));
                    }
                }
                // Each message item says what it is for; its text goes to a block of its own.
                "response.output_item.added" if v["item"]["type"] == "message" => {
                    let phase = phase_of(&v["item"]["phase"]);
                    acc.message(phase);
                    deltas.push(StreamEvent::MessageStarted { phase });
                }
                "response.output_item.done" if v["item"]["type"] == "reasoning" => {
                    if let Some(enc) = v["item"]["encrypted_content"].as_str() {
                        match acc.blocks.last_mut() {
                            Some(Block::Thinking { native, .. }) if native.is_none() => {
                                *native = Some(Value::from(enc));
                            }
                            _ => acc.blocks.push(Block::Thinking {
                                text: String::new(),
                                native: Some(Value::from(enc)),
                            }),
                        }
                    }
                }
                "response.output_item.added"
                    if matches!(
                        v["item"]["type"].as_str(),
                        Some("function_call" | "custom_tool_call")
                    ) =>
                {
                    let item = &v["item"];
                    let text = item["type"] == "custom_tool_call";
                    let id = item["call_id"].as_str().unwrap_or_default().to_string();
                    let name = item["name"].as_str().unwrap_or_default().to_string();
                    deltas.push(StreamEvent::ToolCallStarted {
                        id: id.clone(),
                        name: name.clone(),
                    });
                    let args = item[if text { "input" } else { "arguments" }]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    acc.blocks.push(Block::Tool {
                        id,
                        name,
                        args,
                        text,
                    });
                    if let Some(item_id) = item["id"].as_str() {
                        items.insert(item_id.to_string(), acc.blocks.len() - 1);
                    }
                }
                "response.function_call_arguments.delta"
                | "response.custom_tool_call_input.delta" => {
                    if let Some(&i) = v["item_id"].as_str().and_then(|id| items.get(id))
                        && let Block::Tool { args, .. } = &mut acc.blocks[i]
                    {
                        args.push_str(v["delta"].as_str().unwrap_or_default());
                    }
                }
                "response.output_item.done"
                    if matches!(
                        v["item"]["type"].as_str(),
                        Some("function_call" | "custom_tool_call")
                    ) =>
                {
                    // The finished item is authoritative.
                    let field = if v["item"]["type"] == "custom_tool_call" {
                        "input"
                    } else {
                        "arguments"
                    };
                    if let Some(&i) = v["item"]["id"].as_str().and_then(|id| items.get(id))
                        && let Block::Tool { args, .. } = &mut acc.blocks[i]
                        && let Some(full) = v["item"][field].as_str()
                    {
                        *args = full.to_string();
                    }
                }
                "response.completed" | "response.incomplete" => {
                    let u = &v["response"]["usage"];
                    let cached = u["input_tokens_details"]["cached_tokens"]
                        .as_u64()
                        .unwrap_or(0);
                    acc.usage.input = u["input_tokens"]
                        .as_u64()
                        .unwrap_or(0)
                        .saturating_sub(cached);
                    acc.usage.cache_read = cached;
                    acc.usage.output = u["output_tokens"].as_u64().unwrap_or(0);
                    if let Some(tier) = v["response"]["service_tier"].as_str() {
                        acc.usage.tier = Some(tier.to_owned());
                    }
                    acc.stop = Some(if ty == "response.incomplete" {
                        StopReason::Length
                    } else if acc.has_tools() {
                        StopReason::ToolUse
                    } else {
                        StopReason::Stop
                    });
                    return false;
                }
                "response.failed" | "error" => {
                    let err = if ty == "error" {
                        if v["error"].is_object() {
                            &v["error"]
                        } else {
                            &v
                        }
                    } else {
                        &v["response"]["error"]
                    };
                    let message = err["message"]
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| err.to_string());
                    let code = err["code"].as_str().unwrap_or_default();
                    failure = Some(ProviderError::new(
                        kind_of(code),
                        if code.is_empty() {
                            message
                        } else {
                            format!("{code}: {message}")
                        },
                    ));
                    return false;
                }
                _ => {}
            }
            true
        })
        .await;
        let end = match (end, failure) {
            (ReadEnd::Closed, _) => return,
            (_, Some(e)) => Some(StopReason::Error(e)),
            (ReadEnd::Aborted, _) => Some(StopReason::Aborted),
            (ReadEnd::Network(m), _) => {
                Some(StopReason::Error(ProviderError::new(ErrorKind::Network, m)))
            }
            (ReadEnd::Eof | ReadEnd::Stopped, _) => None,
        };
        http::finish(&tx, acc.finish(end)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura_core::{Native, ToolChoice};

    fn req() -> ModelRequest {
        ModelRequest::new(
            "m",
            vec![
                Message::user("hi"),
                Message::system_note("note"),
                Message::new(
                    Role::Assistant,
                    vec![
                        Content::Thinking {
                            text: "t".into(),
                            native: Some(Native::new("enc")),
                        },
                        Content::ToolCall {
                            id: "c1".into(),
                            name: "read".into(),
                            input: json!({"path": "a"}),
                        },
                    ],
                ),
                Message::new(
                    Role::Tool,
                    vec![Content::ToolResult {
                        call_id: "c1".into(),
                        output: "x".into(),
                        is_error: false,
                        media: vec![],
                    }],
                ),
            ],
        )
        .system("sys")
        .tools(vec![ToolSpec::new(
            "read",
            "Read.",
            json!({"type": "object"}),
        )])
        .max_tokens(100)
    }

    #[test]
    fn one_conversation_keeps_one_cache_key() {
        let p = Responses::new("http://x");
        let first = p.body(&req()).unwrap();
        let key = first["prompt_cache_key"].as_str().unwrap().to_string();
        assert_eq!(key.len(), 36);
        assert_eq!(&key[14..15], "4");
        // Later calls of the conversation append to it: the same key.
        let mut longer = req();
        longer.messages.push(Message::user("and then?"));
        assert_eq!(p.body(&longer).unwrap()["prompt_cache_key"], key.as_str());
        // Another conversation, or another system prompt: another key.
        let mut other = req();
        other.messages[0] = Message::user("something else");
        assert_ne!(p.body(&other).unwrap()["prompt_cache_key"], key.as_str());
        assert_ne!(
            p.body(&req().system("other")).unwrap()["prompt_cache_key"],
            key.as_str()
        );
    }

    #[test]
    fn a_breakpoint_goes_before_the_notes_at_the_end() {
        let mark = json!({ "mode": "explicit" });
        let on = Responses::new("http://x").cache_breakpoints(CacheMarkers::All);
        // Without notes at the end, the API's own breakpoint is in the right place.
        let plain = on.body(&req()).unwrap();
        assert_eq!(plain, Responses::new("http://x").body(&req()).unwrap());

        let mut noted = req();
        noted.messages.push(Message::system_note("the time"));
        noted.messages.push(Message::system_note("the place"));
        let b = on.body(&noted).unwrap();
        assert_eq!(
            b["input"][5]["output"],
            json!([{ "type": "input_text", "text": "x", "prompt_cache_breakpoint": mark }])
        );
        assert_eq!(b.to_string().matches("prompt_cache_breakpoint").count(), 1);
        let off = Responses::new("http://x").body(&noted).unwrap();
        assert_eq!(off["input"][5]["output"], "x");

        // A reply without a result yet can't be marked: the text before it is.
        noted.messages.remove(3);
        let b = on.body(&noted).unwrap();
        assert_eq!(b["input"][2]["content"][0]["prompt_cache_breakpoint"], mark);
        assert_eq!(b["input"][3], off["input"][3]);
        assert_eq!(b["input"][4], off["input"][4]);

        // After the first prompt, the prompt's text is marked.
        noted.messages.drain(1..3);
        let b = on.body(&noted).unwrap();
        assert_eq!(b["input"][1]["content"][0]["prompt_cache_breakpoint"], mark);
        // An image takes the mark as text does.
        let mut image = noted.clone();
        image.messages[0]
            .content
            .push(Content::image("image/png", "AAAA"));
        let b = on.body(&image).unwrap();
        assert_eq!(b["input"][1]["content"][1]["prompt_cache_breakpoint"], mark);
        // Only the models named get it.
        let some = |prefix: &str| {
            Responses::new("http://x")
                .cache_breakpoints(CacheMarkers::ForModels(vec![prefix.into()]))
                .body(&noted)
                .unwrap()
                .to_string()
                .contains("prompt_cache_breakpoint")
        };
        assert!(some(&noted.model) && !some("another"));
        // Notes alone have nothing before them to mark.
        noted.messages.remove(0);
        let b = on.body(&noted).unwrap();
        assert!(!b.to_string().contains("prompt_cache_breakpoint"));
    }

    #[test]
    fn plain_body() {
        let b = Responses::new("http://x").body(&req()).unwrap();
        assert_eq!(b["store"], false);
        assert_eq!(b["stream"], true);
        assert_eq!(b["max_output_tokens"], 100);
        assert_eq!(b["tools"][0]["type"], "function");
        let [system, input @ ..] = b["input"].as_array().unwrap().as_slice() else {
            panic!("no input")
        };
        let text = json!([{ "type": "input_text", "text": "sys" }]);
        assert_eq!(
            system,
            &json!({ "type": "message", "role": "developer", "content": text })
        );
        assert!(b.get("instructions").is_none());
        let none = Responses::new("http://x").body(&req().system("")).unwrap();
        assert_eq!(none["input"].as_array().unwrap(), input);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1]["role"], "user", "system notes go as user text");
        assert_eq!(input[2]["type"], "reasoning");
        assert_eq!(input[2]["encrypted_content"], "enc");
        assert_eq!(input[3]["type"], "function_call");
        assert!(input[3].get("namespace").is_none());
        assert_eq!(input[4]["type"], "function_call_output");
        assert!(b.get("reasoning").is_none());
        assert_eq!(b["tool_choice"], "auto");
        // The API's own default stands.
        assert!(b.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn a_reasoning_summary_is_sent_only_when_asked_for() {
        let r = req().reasoning(manifatura_core::Effort::High);
        let b = Responses::new("http://x").body(&r).unwrap();
        assert_eq!(b["reasoning"], json!({ "effort": "high" }));
        let b = Responses::new("http://x")
            .reasoning_summary(ReasoningSummary::Auto)
            .body(&r)
            .unwrap();
        assert_eq!(
            b["reasoning"],
            json!({ "effort": "high", "summary": "auto" })
        );
        let b = Responses::new("http://x")
            .reasoning_summary(ReasoningSummary::Concise)
            .body(&req())
            .unwrap();
        assert_eq!(b["reasoning"], json!({ "summary": "concise" }));
    }

    #[test]
    fn tool_choice_off_keeps_the_tools() {
        let b = Responses::new("http://x")
            .body(&req().tool_choice(ToolChoice::Off))
            .unwrap();
        assert_eq!(b["tool_choice"], "none");
        assert_eq!(b["tools"][0]["name"], "read");
    }

    #[test]
    fn namespaced_body_without_max_tokens() {
        let b = Responses::new("http://x")
            .namespace("ws", "Workspace tools")
            .max_output_tokens(false)
            .body(&req())
            .unwrap();
        assert!(b.get("max_output_tokens").is_none());
        assert_eq!(b["tools"][0]["type"], "namespace");
        assert_eq!(b["tools"][0]["name"], "ws");
        assert_eq!(b["tools"][0]["tools"][0]["name"], "read");
        assert_eq!(b["input"][4]["namespace"], "ws");
    }

    #[test]
    fn text_tools_are_custom_and_replay_as_custom_calls() {
        let req = ModelRequest::new(
            "m",
            vec![
                Message::user("patch it"),
                Message::new(
                    Role::Assistant,
                    vec![
                        Content::ToolCall {
                            id: "c1".into(),
                            name: "apply_patch".into(),
                            input: json!({ "input": "*** Begin Patch\n*** End Patch" }),
                        },
                        Content::ToolCall {
                            id: "c2".into(),
                            name: "read".into(),
                            input: json!({ "path": "a" }),
                        },
                    ],
                ),
                Message::new(
                    Role::Tool,
                    vec![
                        Content::ToolResult {
                            call_id: "c1".into(),
                            output: "done".into(),
                            is_error: false,
                            media: vec![],
                        },
                        Content::ToolResult {
                            call_id: "c2".into(),
                            output: "x".into(),
                            is_error: false,
                            media: vec![],
                        },
                    ],
                ),
            ],
        )
        .tools(vec![
            ToolSpec::new("read", "Read.", json!({"type": "object"})),
            ToolSpec::text("apply_patch", "Patch.", Some(Grammar::lark("start: \"x\""))),
            ToolSpec::text("note", "Free text.", None),
        ]);
        let b = Responses::new("http://x")
            .namespace("ws", "Workspace tools")
            .body(&req)
            .unwrap();
        let tools = b["tools"].as_array().unwrap();
        assert_eq!(
            tools.len(),
            3,
            "the namespace, then the free-form tools beside it"
        );
        assert_eq!(tools[0]["type"], "namespace");
        assert_eq!(tools[0]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(tools[1]["type"], "custom");
        assert_eq!(tools[1]["name"], "apply_patch");
        assert_eq!(tools[1]["format"]["type"], "grammar");
        assert_eq!(tools[1]["format"]["syntax"], "lark");
        assert_eq!(tools[1]["format"]["definition"], "start: \"x\"");
        assert_eq!(tools[2]["format"], json!({ "type": "text" }));

        let input = b["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "custom_tool_call");
        assert_eq!(input[1]["input"], "*** Begin Patch\n*** End Patch");
        assert!(input[1].get("namespace").is_none());
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["namespace"], "ws");
        assert_eq!(input[3]["type"], "custom_tool_call_output");
        assert_eq!(input[3]["call_id"], "c1");
        assert_eq!(input[4]["type"], "function_call_output");
    }

    #[test]
    fn structured_output_and_media_serialize_in_responses_format() {
        let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"]});
        let closed = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"], "additionalProperties": false});
        let r = ModelRequest::new(
            "gpt-5",
            vec![Message::new(
                Role::User,
                vec![
                    Content::image("image/png", "AAAA"),
                    Content::image_url("image/png", "https://example.com/a.png"),
                    Content::media("application/pdf", "JVBERi0="),
                    Content::media_url("application/pdf", "https://example.com/a.pdf"),
                ],
            )],
        )
        .output(OutputFormat::json_schema("plan", schema));
        let b = Responses::new("http://x").body(&r).unwrap();
        assert_eq!(
            b["text"]["format"],
            json!({"type": "json_schema", "name": "plan", "schema": closed, "strict": true})
        );
        let content = b["input"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "input_image");
        assert_eq!(content[1]["image_url"], "https://example.com/a.png");
        assert_eq!(content[2]["type"], "input_file");
        assert_eq!(
            content[2]["file_data"],
            "data:application/pdf;base64,JVBERi0="
        );
        assert_eq!(content[3]["file_url"], "https://example.com/a.pdf");
    }

    #[test]
    fn codes() {
        assert_eq!(
            kind_of("subscription_sharing_usage_limit_exceeded"),
            ErrorKind::RateLimited
        );
        assert_eq!(
            kind_of("subscription_sharing_invalid_user"),
            ErrorKind::Auth
        );
        assert_eq!(kind_of("server_is_overloaded"), ErrorKind::Server);
    }

    /// A batch of two calls, whose first result holds an image.
    fn with_tool_image(model: &str, is_error: bool) -> ModelRequest {
        let call = |id: &str| Content::ToolCall {
            id: id.into(),
            name: "read".into(),
            input: json!({}),
        };
        let result =
            |id: &str, output: &str, media: Vec<manifatura_core::Media>| Content::ToolResult {
                call_id: id.into(),
                output: output.into(),
                is_error: is_error && !media.is_empty(),
                media,
            };
        let image = manifatura_core::Media::base64("image/png", "iVBO");
        ModelRequest::new(
            model,
            vec![
                Message::user("look"),
                Message::new(Role::Assistant, vec![call("c1"), call("c2")]),
                Message::new(
                    Role::Tool,
                    vec![
                        result("c1", "a.png: PNG image.", vec![image]),
                        result("c2", "text", vec![]),
                    ],
                ),
            ],
        )
    }

    #[test]
    fn an_image_a_tool_returned_goes_in_its_output() {
        let body = Responses::new("http://localhost")
            .body(&with_tool_image("m", false))
            .unwrap();
        let outputs: Vec<&Value> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "function_call_output")
            .map(|i| &i["output"])
            .collect();
        assert_eq!(
            outputs[0][0],
            json!({ "type": "input_text", "text": "a.png: PNG image." })
        );
        assert_eq!(outputs[0][1]["type"], "input_image");
        assert_eq!(outputs[0][1]["image_url"], "data:image/png;base64,iVBO");
        assert_eq!(outputs[1], "text");
    }
}
