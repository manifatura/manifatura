//! OpenAI-compatible Chat Completions: OpenAI, OpenRouter, llama.cpp's `llama-server`, vLLM and
//! other compatible servers. How a server differs from OpenAI's own API is a [`Compat`].
//!
//! [`OpenAi::models`](manifatura_core::Provider::models) lists a server's `/models`, with what
//! the server says of each: OpenRouter's limits and reasoning levels, vLLM's `max_model_len`,
//! llama.cpp's context size from its `/props`. What it does not say is filled in: a 200,000
//! token window, and a quarter of it (at most 32,000) for output.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use manifatura_core::{
    Abort, Content, Effort, ErrorKind, MediaSource, Message, ModelInfo, ModelRequest, OutputFormat,
    Provider, ProviderError, Reasoning, Response, Role, StopReason, StreamEvent, system_note_text,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acc::{Acc, Block};
use crate::cache::{CacheTtl, trailing_notes};
use crate::compat::{Compat, EffortParam, MaxTokensField, ReasoningReplay};
use crate::http::{self, SendError};
use crate::sse::{self, ReadEnd};

/// The OpenAI API's base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// OpenRouter's base URL.
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// A provider for the OpenAI chat completions API, and servers compatible with it (OpenRouter,
/// llama.cpp, vLLM, hosted APIs).
#[derive(Clone)]
pub struct OpenAi {
    key: Option<String>,
    base: String,
    compat: Compat,
    headers: Vec<(String, String)>,
    http: http::Http,
    /// What the last listing said, by model id.
    listed: Arc<RwLock<HashMap<String, ModelInfo>>>,
}

/// Leaves the key out.
impl std::fmt::Debug for OpenAi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAi")
            .field("base", &self.base)
            .field("key", &self.key.as_ref().map(|_| "…"))
            .field("compat", &self.compat)
            .finish_non_exhaustive()
    }
}

impl OpenAi {
    /// The OpenAI API.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::compatible(DEFAULT_BASE_URL)
            .key(api_key)
            .compat(Compat::openai())
    }

    /// OpenRouter, with its [`Compat::openrouter`]. To be credited on OpenRouter, add its
    /// `HTTP-Referer` and `X-OpenRouter-Title` headers with [`header`](Self::header).
    pub fn openrouter(api_key: impl Into<String>) -> Self {
        Self::compatible(OPENROUTER_BASE_URL)
            .key(api_key)
            .compat(Compat::openrouter())
    }

    /// A compatible server without authentication, e.g. `http://localhost:8080/v1`.
    pub fn compatible(base_url: impl Into<String>) -> Self {
        Self {
            key: None,
            base: base_url.into().trim_end_matches('/').to_string(),
            compat: Compat::default(),
            headers: Vec::new(),
            http: http::Http::default(),
            listed: Arc::default(),
        }
    }

    /// Sends `api_key` as a bearer token.
    pub fn key(mut self, api_key: impl Into<String>) -> Self {
        self.key = Some(api_key.into());
        self
    }

    /// Another base URL, e.g. `http://localhost:8080/v1`.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base = url.into().trim_end_matches('/').to_string();
        self
    }

    /// How the server differs from OpenAI's API.
    pub fn compat(mut self, compat: Compat) -> Self {
        self.compat = compat;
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

    fn request(&self, r: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut r = r;
        if let Some(k) = &self.key {
            r = r.bearer_auth(k);
        }
        for (name, value) in &self.headers {
            r = r.header(name, value);
        }
        r
    }

    /// The server's `/models`, and llama.cpp's context size when it lists none.
    async fn list(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let client = self.http.client();
        let get = |url: String| {
            let client = client.clone();
            async move {
                let resp = self.request(client.get(&url)).send().await.map_err(|e| {
                    ProviderError::new(
                        ErrorKind::Network,
                        format!("could not reach {url}: {}", http::error_chain(&e)),
                    )
                })?;
                let status = resp.status().as_u16();
                let body = resp.text().await.unwrap_or_default();
                if !(200..300).contains(&status) {
                    return Err(http::classify(status, &body));
                }
                serde_json::from_str::<Value>(&body).map_err(|e| {
                    ProviderError::new(ErrorKind::Other, format!("{url} did not answer JSON: {e}"))
                })
            }
        };
        let listing = get(format!("{}/models", self.base)).await?;
        let entries = listing["data"]
            .as_array()
            .or(listing["models"].as_array())
            .cloned()
            .unwrap_or_default();
        // llama.cpp says the context it was started with at `/props`, next to `/v1`.
        let mut served_context = None;
        if entries.iter().any(|m| context_of(m).is_none())
            && let Some(root) = self.base.strip_suffix("/v1")
            && let Ok(props) = get(format!("{root}/props")).await
        {
            served_context = props["default_generation_settings"]["n_ctx"]
                .as_u64()
                .map(|n| n as u32);
        }
        Ok(entries
            .iter()
            .filter_map(|m| listed(m, served_context))
            .collect())
    }
}

/// A listed model's context window, where the listing gives one.
fn context_of(m: &Value) -> Option<u32> {
    m["context_length"]
        .as_u64()
        .or(m["max_model_len"].as_u64())
        .or(m["top_provider"]["context_length"].as_u64())
        .map(|n| n as u32)
}

/// A model from a `/models` listing, with what it says of the model.
fn listed(m: &Value, served_context: Option<u32>) -> Option<ModelInfo> {
    let id = m["id"].as_str().filter(|id| !id.is_empty())?;
    let name = m["name"].as_str().unwrap_or_else(|| file_name(id));
    let images = m["architecture"]["input_modalities"]
        .as_array()
        .is_some_and(|ms| ms.iter().any(|x| x == "image"));
    let mut info = ModelInfo::new(id)
        .name(name)
        .reasoning(reasoning_of(m))
        .images(images);
    // What the server doesn't say stays unknown.
    info.context_window = context_of(m).or(served_context);
    info.max_output = m["top_provider"]["max_completion_tokens"]
        .as_u64()
        .map(|n| n as u32);
    Some(info)
}

/// llama-server names a model by its file unless started with `--alias`: its name is the file's.
fn file_name(id: &str) -> &str {
    let name = id.rsplit('/').next().unwrap_or(id);
    let name = name.strip_suffix(".gguf").unwrap_or(name);
    if name.is_empty() { id } else { name }
}

/// The levels a listed model takes: OpenRouter's `reasoning.supported_efforts`, with `none`
/// only where reasoning is not mandatory; none when its `supported_parameters` leave reasoning
/// out; unknown when the listing does not say.
fn reasoning_of(m: &Value) -> Reasoning {
    let r = &m["reasoning"];
    if let Some(efforts) = r["supported_efforts"].as_array() {
        let mandatory = r["mandatory"].as_bool().unwrap_or(false);
        let mut levels: Vec<Effort> = efforts
            .iter()
            .filter_map(|e| e.as_str().and_then(Effort::parse))
            .filter(|e| *e != Effort::Off || !mandatory)
            .collect();
        levels.sort();
        levels.dedup();
        return Reasoning::Efforts(levels);
    }
    match m["supported_parameters"].as_array() {
        Some(params)
            if !params
                .iter()
                .any(|p| p == "reasoning" || p == "reasoning_effort") =>
        {
            Reasoning::None
        }
        _ => Reasoning::Unknown,
    }
}

impl Provider for OpenAi {
    fn stream(&self, req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        let this = self.clone();
        http::spawn_stream(abort, move |tx, abort| this.run(req, abort, tx))
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        self.listed.read().unwrap().get(model).cloned()
    }

    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        Box::pin(async move {
            let models = self.list().await?;
            *self.listed.write().unwrap() =
                models.iter().map(|m| (m.id.clone(), m.clone())).collect();
            Ok(models)
        })
    }
}

pub(crate) fn body(req: &ModelRequest, compat: &Compat) -> Result<Value, ProviderError> {
    let mut msgs = Vec::new();
    if !req.system.is_empty() {
        msgs.push(json!({ "role": "system", "content": req.system }));
    }
    let (lasting, notes) = req
        .messages
        .split_at(req.messages.len() - trailing_notes(&req.messages).len());
    for m in lasting {
        push_message(&mut msgs, m, compat.replay)?;
    }
    if compat.cache.applies(&req.model) {
        mark_cache(&mut msgs, CacheTtl::marker(compat.cache_ttl));
    }
    for m in notes {
        push_message(&mut msgs, m, compat.replay)?;
    }
    let mut b = json!({
        "model": req.model,
        "messages": msgs,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if !req.tools.is_empty() {
        b["tools"] = req
            .tools
            .iter()
            .map(|t| {
                json!({ "type": "function", "function": {
                    "name": t.name, "description": t.description, "parameters": t.input_schema } })
            })
            .collect();
        if !req.tool_choice.is_auto() {
            b["tool_choice"] = json!(req.tool_choice.as_str());
        }
    }
    if let Some(n) = req.max_tokens {
        let field = match compat.max_tokens {
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
            _ => "max_tokens",
        };
        b[field] = json!(n);
    }
    if let Some(e) = req.reasoning {
        match compat.effort {
            EffortParam::ReasoningEffort => b["reasoning_effort"] = json!(e.as_str()),
            EffortParam::Object => b["reasoning"] = json!({ "effort": e.as_str() }),
            _ => {}
        }
    }
    if let Some(output) = &req.output {
        if !compat.structured_outputs {
            return Err(ProviderError::new(
                ErrorKind::InvalidRequest,
                "structured outputs are disabled in this provider's Compat settings",
            ));
        }
        b["response_format"] = match output {
            OutputFormat::JsonObject => json!({ "type": "json_object" }),
            OutputFormat::JsonSchema {
                name,
                schema,
                strict,
            } => {
                let enforced = strict.then(|| crate::schema::strict(schema)).flatten();
                json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": name,
                        "strict": enforced.is_some(),
                        "schema": enforced.as_ref().unwrap_or(schema),
                    }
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

/// Marks the system prompt and the latest message with a text part for the cache: the prompt
/// stays the same, and the marker on the latest message moves forward each turn.
fn mark_cache(msgs: &mut [Value], marker: Value) {
    let mark = |m: &mut Value| {
        let parts = match m["content"].take() {
            Value::String(text) if !text.is_empty() => json!([{ "type": "text", "text": text }]),
            Value::Array(parts) => Value::Array(parts),
            other => {
                m["content"] = other;
                return false;
            }
        };
        m["content"] = parts;
        match m["content"].as_array_mut().and_then(|p| p.last_mut()) {
            Some(last) => {
                last["cache_control"] = marker.clone();
                true
            }
            None => false,
        }
    };
    if let Some(system) = msgs.first_mut().filter(|m| m["role"] == "system") {
        mark(system);
    }
    if let Some(i) = (1..msgs.len())
        .rev()
        .find(|i| msgs[*i]["content"].is_string())
    {
        mark(&mut msgs[i]);
    }
}

fn push_message(
    out: &mut Vec<Value>,
    m: &Message,
    replay: ReasoningReplay,
) -> Result<(), ProviderError> {
    match m.role {
        Role::Tool => {
            // A tool message takes text only, and the tool messages of a batch stay together:
            // what they returned besides text follows them, as the user's.
            let mut after = Vec::new();
            for c in &m.content {
                // The API has no error mark on a tool result: the output goes as it is, and an
                // app that wants the model to read a failure as one words it in a hook.
                if let Content::ToolResult {
                    call_id,
                    output,
                    media,
                    ..
                } = c
                {
                    out.push(json!({ "role": "tool", "tool_call_id": call_id, "content": output }));
                    if !media.is_empty() {
                        let of = output.lines().next().unwrap_or_default();
                        let of = format!("Returned by tool call {call_id}: {of}");
                        after.push(json!({ "type": "text", "text": of }));
                    }
                    for m in media {
                        after.push(openai_media_part(&m.media_type, &m.source)?);
                    }
                }
            }
            if !after.is_empty() {
                out.push(json!({ "role": "user", "content": after }));
            }
        }
        Role::Assistant => {
            let text = m.text();
            let calls: Vec<Value> = m
                .content
                .iter()
                .filter_map(|c| match c {
                    Content::ToolCall { id, name, input } => Some(json!({
                        "id": id, "type": "function",
                        "function": { "name": name, "arguments": input.to_string() }
                    })),
                    _ => None,
                })
                .collect();
            let details = match replay {
                ReasoningReplay::None => Vec::new(),
                ReasoningReplay::Details | ReasoningReplay::AsReceived => sent_details(m),
            };
            if text.is_empty() && calls.is_empty() && details.is_empty() {
                return Ok(());
            }
            let mut v = json!({ "role": "assistant", "content": if text.is_empty() { Value::Null } else { json!(text) } });
            if !calls.is_empty() {
                v["tool_calls"] = json!(calls);
            }
            if !details.is_empty() {
                v["reasoning_details"] = json!(details);
            } else if replay == ReasoningReplay::AsReceived
                && let Some((field, reasoning)) = sent_reasoning(m)
            {
                v[field] = json!(reasoning);
            }
            out.push(v);
        }
        // System notes go in as user text: many local chat templates allow only one leading
        // system message.
        Role::User | Role::System => {
            let mut parts = Vec::new();
            for c in &m.content {
                match c {
                    Content::Text { text, .. } if m.role == Role::System => {
                        parts.push(json!({ "type": "text", "text": system_note_text(text) }));
                    }
                    Content::Text { text, .. } => {
                        parts.push(json!({ "type": "text", "text": text }));
                    }
                    Content::Media { media_type, source } => {
                        parts.push(openai_media_part(media_type, source)?);
                    }
                    _ => {}
                }
            }
            if parts.is_empty() {
                return Ok(());
            }
            // Plain strings are the most widely supported form.
            let content = if parts.iter().all(|p| p["type"] == "text") {
                json!(
                    parts
                        .iter()
                        .map(|p| p["text"].as_str().unwrap_or_default())
                        .collect::<Vec<_>>()
                        .join("\n\n")
                )
            } else {
                json!(parts)
            };
            out.push(json!({ "role": "user", "content": content }));
        }
    }
    Ok(())
}

fn openai_media_part(media_type: &str, source: &MediaSource) -> Result<Value, ProviderError> {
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
        return Ok(json!({
            "type": "image_url",
            "image_url": { "url": url }
        }));
    }
    if let Some(sub) = media_type.strip_prefix("audio/") {
        let format = match sub {
            "mpeg" | "mp3" => "mp3",
            "wav" | "x-wav" => "wav",
            other => other,
        };
        return match source {
            MediaSource::Base64(data) => Ok(json!({
                "type": "input_audio",
                "input_audio": { "data": data, "format": format }
            })),
            MediaSource::Url(_) => Err(ProviderError::new(
                ErrorKind::InvalidRequest,
                "OpenAI Chat Completions audio requires inline base64 data",
            )),
            _ => Err(ProviderError::new(
                ErrorKind::InvalidRequest,
                "unsupported MediaSource variant",
            )),
        };
    }
    Err(ProviderError::new(
        ErrorKind::InvalidRequest,
        format!("OpenAI Chat Completions does not support media type `{media_type}`"),
    ))
}

/// The fields servers stream reasoning text in: the first with text in a chunk is the one read,
/// as some servers fill both with the same text.
const REASONING_FIELDS: [&str; 2] = ["reasoning_content", "reasoning"];

/// The `reasoning_details` the server sent with this message, unchanged and in order.
fn sent_details(m: &Message) -> Vec<Value> {
    m.content
        .iter()
        .filter_map(|c| match c {
            Content::Thinking {
                native: Some(n), ..
            } => n.data["reasoning_details"].as_array(),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect()
}

/// The reasoning text the server sent with this message, and the field it came in.
fn sent_reasoning(m: &Message) -> Option<(&'static str, String)> {
    let mut sent = m.content.iter().filter_map(|c| match c {
        Content::Thinking {
            text,
            native: Some(n),
        } if !text.is_empty() => {
            let name = n.data["reasoning_field"].as_str()?;
            let field = REASONING_FIELDS.into_iter().find(|f| *f == name)?;
            Some((field, text.as_str()))
        }
        _ => None,
    });
    let (field, first) = sent.next()?;
    let text = sent.fold(first.to_owned(), |all, (_, t)| all + "\n" + t);
    Some((field, text))
}

/// Folds a streamed `reasoning_details` item into those so far: a piece of an item already
/// started (same `index`) extends its text, the rest are new items.
fn merge_detail(details: &mut Vec<Value>, item: &Value) {
    let index = item.get("index");
    let same = details
        .iter_mut()
        .find(|d| index.is_some() && d.get("index") == index && d["type"] == item["type"]);
    let Some(d) = same else {
        details.push(item.clone());
        return;
    };
    let Some(fields) = item.as_object() else {
        return;
    };
    for (k, v) in fields {
        match (k.as_str(), v) {
            ("text" | "summary" | "data", Value::String(piece)) => {
                let mut whole = d[k].as_str().unwrap_or_default().to_string();
                whole.push_str(piece);
                d[k] = json!(whole);
            }
            (_, Value::Null) => {}
            _ => d[k] = v.clone(),
        }
    }
}

/// The readable text in a `reasoning_details` piece.
fn detail_text(item: &Value) -> Option<&str> {
    match item["type"].as_str()? {
        "reasoning.text" => item["text"].as_str(),
        "reasoning.summary" => item["summary"].as_str(),
        _ => None,
    }
}

impl OpenAi {
    async fn run(self, req: ModelRequest, abort: Abort, tx: mpsc::Sender<StreamEvent>) {
        let body = match body(&req, &self.compat) {
            Ok(b) => b.to_string(),
            Err(e) => return http::finish(&tx, Response::failed(e)).await,
        };
        let url = format!("{}/chat/completions", self.base);
        let client = self.http.client();
        let resp = http::send(
            || {
                self.request(
                    client
                        .post(&url)
                        .header("content-type", "application/json")
                        .body(body.clone()),
                )
            },
            &abort,
        )
        .await;
        let resp = match resp {
            Ok(r) => r,
            Err(SendError::Aborted) => {
                return http::finish(&tx, Acc::default().finish(Some(StopReason::Aborted))).await;
            }
            Err(SendError::Failed(e)) => {
                return http::finish(&tx, Response::failed(e)).await;
            }
        };

        let mut acc = Acc::default();
        let mut tools: HashMap<u64, usize> = HashMap::new();
        let mut details: Vec<Value> = Vec::new();
        // The field the server streams its reasoning text in.
        let mut field = None;
        let mut failure = None;
        let mut done = false;
        let end = sse::read(resp, &abort, &tx, |e, deltas| {
            if e.data.trim() == "[DONE]" {
                done = true;
                return false;
            }
            let Ok(v) = serde_json::from_str::<Value>(&e.data) else {
                return true;
            };
            if let Some(err) = v.get("error") {
                let message = err["message"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| err.to_string());
                failure = Some(match err["code"].as_u64() {
                    Some(code) => ProviderError::new(
                        http::classify(code as u16, &err.to_string()).kind,
                        message,
                    ),
                    None => ProviderError::new(ErrorKind::Other, message),
                });
                return false;
            }
            if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                let cached = u["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(0);
                let written = u["prompt_tokens_details"]["cache_write_tokens"]
                    .as_u64()
                    .unwrap_or(0);
                acc.usage.input = u["prompt_tokens"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_sub(cached + written);
                acc.usage.cache_read = cached;
                acc.usage.cache_write = written;
                acc.usage.output = u["completion_tokens"].as_u64().unwrap_or(0);
                // What the host charged, when it says (OpenRouter).
                if let Some(cost) = u["cost"].as_number() {
                    acc.usage.cost = crate::picodollars(cost);
                }
            }
            if let Some(tier) = v["service_tier"].as_str() {
                acc.usage.tier = Some(tier.to_owned());
            }
            let c = &v["choices"][0];
            let d = &c["delta"];
            let plain = REASONING_FIELDS.into_iter().find_map(|f| {
                let text = d[f].as_str().filter(|t| !t.is_empty())?;
                field.get_or_insert(f);
                Some(text)
            });
            let mut reasoning = plain.unwrap_or_default().to_string();
            if let Some(items) = d["reasoning_details"].as_array() {
                for item in items {
                    if plain.is_none()
                        && let Some(t) = detail_text(item)
                    {
                        reasoning.push_str(t);
                    }
                    merge_detail(&mut details, item);
                }
            }
            if !reasoning.is_empty() {
                acc.thinking(&reasoning);
                deltas.push(StreamEvent::ReasoningDelta(reasoning));
            }
            if let Some(t) = d["content"].as_str()
                && !t.is_empty()
            {
                acc.text(t);
                deltas.push(StreamEvent::TextDelta(t.to_string()));
            }
            if let Some(calls) = d["tool_calls"].as_array() {
                for (pos, tc) in calls.iter().enumerate() {
                    let key = tc["index"].as_u64().unwrap_or(pos as u64);
                    let f = &tc["function"];
                    let i = *tools.entry(key).or_insert_with(|| {
                        let id = tc["id"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("call_{key}"));
                        let name = f["name"].as_str().unwrap_or_default().to_string();
                        deltas.push(StreamEvent::ToolCallStarted {
                            id: id.clone(),
                            name: name.clone(),
                        });
                        acc.blocks.push(Block::Tool {
                            id,
                            name,
                            args: String::new(),
                            text: false,
                        });
                        acc.blocks.len() - 1
                    });
                    if let Block::Tool { args, name, .. } = &mut acc.blocks[i] {
                        if name.is_empty() {
                            name.push_str(f["name"].as_str().unwrap_or_default());
                        }
                        args.push_str(f["arguments"].as_str().unwrap_or_default());
                    }
                }
            }
            if let Some(r) = c["finish_reason"].as_str() {
                acc.stop = Some(match r {
                    "tool_calls" | "function_call" => StopReason::ToolUse,
                    "length" => StopReason::Length,
                    _ => StopReason::Stop,
                });
            }
            true
        })
        .await;
        // Reasoning the server needs back rides on the reply's first reasoning block.
        if self.compat.replay != ReasoningReplay::None && !details.is_empty() {
            let state = Some(json!({ "reasoning_details": details }));
            match acc
                .blocks
                .iter_mut()
                .find(|b| matches!(b, Block::Thinking { .. }))
            {
                Some(Block::Thinking { native, .. }) => *native = state,
                _ => acc.blocks.insert(
                    0,
                    Block::Thinking {
                        text: String::new(),
                        native: state,
                    },
                ),
            }
        } else if self.compat.replay == ReasoningReplay::AsReceived
            && let Some(field) = field
        {
            // The block has the text already: its state is only where the text goes back.
            for b in &mut acc.blocks {
                if let Block::Thinking { native, .. } = b {
                    *native = Some(json!({ "reasoning_field": field }));
                }
            }
        }
        // Some local servers report `stop` even when they emitted tool calls.
        if acc.stop == Some(StopReason::Stop) && acc.has_tools() {
            acc.stop = Some(StopReason::ToolUse);
        }
        if done && acc.stop.is_none() {
            acc.stop = Some(if acc.has_tools() {
                StopReason::ToolUse
            } else {
                StopReason::Stop
            });
        }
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
    use manifatura_core::{Native, ToolChoice, ToolSpec};

    #[test]
    fn tool_choice_is_sent_only_with_tools() {
        let c = Compat::default();
        let mut req =
            ModelRequest::new("m", vec![Message::user("hi")]).tool_choice(ToolChoice::Off);
        assert!(body(&req, &c).unwrap().get("tool_choice").is_none());
        req.tools
            .push(ToolSpec::new("t", "d", json!({"type": "object"})));
        assert_eq!(body(&req, &c).unwrap()["tool_choice"], "none");
        req.tool_choice = ToolChoice::Auto;
        assert!(body(&req, &c).unwrap().get("tool_choice").is_none());
    }

    #[test]
    fn compat_spells_limits_and_effort_as_the_server_takes_them() {
        let req = ModelRequest::new("m", vec![Message::user("hi")])
            .max_tokens(100)
            .reasoning(Effort::High);
        let b = body(&req, &Compat::default()).unwrap();
        assert_eq!(
            (b["max_tokens"].clone(), b["reasoning_effort"].clone()),
            (json!(100), json!("high"))
        );
        let b = body(&req, &Compat::openai()).unwrap();
        assert_eq!(b["max_completion_tokens"], 100);
        let b = body(&req, &Compat::openrouter()).unwrap();
        assert_eq!(b["reasoning"], json!({ "effort": "high" }));
        assert!(b.get("reasoning_effort").is_none());
        let b = body(&req, &Compat::default().effort(EffortParam::Omit)).unwrap();
        assert!(b.get("reasoning_effort").is_none() && b.get("reasoning").is_none());
        // No effort chosen: nothing sent.
        let b = body(&ModelRequest::new("m", vec![]), &Compat::openrouter()).unwrap();
        assert!(b.get("reasoning").is_none());
    }

    #[test]
    fn openrouter_marks_the_cache_for_anthropic_and_sends_reasoning_back() {
        let details =
            json!([{ "type": "reasoning.text", "text": "hm", "signature": "s", "index": 0 }]);
        let req = ModelRequest::new(
            "anthropic/claude-x",
            vec![
                Message::user("hi"),
                Message::new(
                    Role::Assistant,
                    vec![
                        Content::Thinking {
                            text: "hm".into(),
                            native: Some(Native::new(json!({ "reasoning_details": details }))),
                        },
                        Content::text("hello"),
                    ],
                ),
                Message::user("again"),
            ],
        )
        .system("sys");
        let b = body(&req, &Compat::openrouter()).unwrap();
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(msgs[2]["reasoning_details"], details);
        assert_eq!(
            msgs[3]["content"][0],
            json!({ "type": "text", "text": "again", "cache_control": { "type": "ephemeral" } })
        );
        assert!(msgs[1]["content"].is_string());
        let ttl = body(&req, &Compat::openrouter().cache_ttl(CacheTtl::OneHour)).unwrap();
        assert_eq!(
            ttl["messages"][0]["content"][0]["cache_control"],
            json!({ "type": "ephemeral", "ttl": "1h" })
        );
        // Notes at the end come after the mark.
        let mut noted = req.clone();
        noted.messages.push(Message::system_note("the time"));
        let b = body(&noted, &Compat::openrouter()).unwrap();
        assert_eq!(b["messages"][3], msgs[3]);
        assert!(b["messages"][4]["content"].is_string());
        // Other models cache by themselves.
        let mut other = req.clone();
        other.model = "openai/gpt-x".into();
        let b = body(&other, &Compat::openrouter()).unwrap();
        assert!(b["messages"][0]["content"].is_string());
        // A server that needs none gets none.
        assert!(
            body(&req, &Compat::default()).unwrap()["messages"][2]
                .get("reasoning_details")
                .is_none()
        );
    }

    #[test]
    fn structured_output_and_media_serialize_and_respect_compat() {
        let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"]});
        let closed = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"], "additionalProperties": false});
        let req = ModelRequest::new(
            "m",
            vec![Message::new(
                Role::User,
                vec![
                    Content::image("image/png", "AAAA"),
                    Content::image_url("image/png", "https://example.com/x.png"),
                    Content::media("audio/wav", "UklGRg=="),
                ],
            )],
        )
        .output(OutputFormat::json_schema("answer", schema));

        let b = body(&req, &Compat::openai()).unwrap();
        assert_eq!(
            b["response_format"],
            json!({
                "type": "json_schema",
                "json_schema": { "name": "answer", "schema": closed, "strict": true }
            })
        );
        let parts = b["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[0]["image_url"]["url"], "data:image/png;base64,AAAA");
        assert_eq!(parts[1]["image_url"]["url"], "https://example.com/x.png");
        assert_eq!(parts[2]["type"], "input_audio");
        assert_eq!(parts[2]["input_audio"]["format"], "wav");

        let err = body(&req, &Compat::default().structured_outputs(false)).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidRequest);

        let pdf_req = ModelRequest::new(
            "m",
            vec![Message::new(
                Role::User,
                vec![Content::media("application/pdf", "AA")],
            )],
        );
        assert_eq!(
            body(&pdf_req, &Compat::openai()).unwrap_err().kind,
            ErrorKind::InvalidRequest
        );
    }

    #[test]
    fn streamed_reasoning_details_join_by_index() {
        let mut d = Vec::new();
        for piece in [
            json!({ "type": "reasoning.text", "text": "Let ", "index": 0 }),
            json!({ "type": "reasoning.text", "text": "me", "signature": null, "index": 0 }),
            json!({ "type": "reasoning.text", "signature": "sig", "index": 0 }),
            json!({ "type": "reasoning.encrypted", "data": "xyz", "index": 1 }),
        ] {
            merge_detail(&mut d, &piece);
        }
        assert_eq!(
            Value::Array(d),
            json!([
                { "type": "reasoning.text", "text": "Let me", "signature": "sig", "index": 0 },
                { "type": "reasoning.encrypted", "data": "xyz", "index": 1 }
            ])
        );
    }

    #[test]
    fn a_listing_says_what_it_knows_and_the_rest_stays_unknown() {
        let openrouter = json!({
            "id": "anthropic/claude-x", "name": "Claude X", "context_length": 1_000_000,
            "top_provider": { "max_completion_tokens": 128_000 },
            "architecture": { "input_modalities": ["text", "image"] },
            "supported_parameters": ["tools", "reasoning"],
            "reasoning": { "supported_efforts": ["high", "low", "none", "medium"], "mandatory": true }
        });
        let m = listed(&openrouter, None).unwrap();
        assert_eq!(
            (m.context_window, m.max_output, m.images),
            (Some(1_000_000), Some(128_000), true)
        );
        assert_eq!(m.name, "Claude X");
        assert_eq!(
            m.reasoning,
            Reasoning::Efforts(vec![Effort::Low, Effort::Medium, Effort::High])
        );

        let optional = json!({ "id": "x", "reasoning": { "supported_efforts": ["none", "low"] } });
        assert_eq!(
            listed(&optional, None).unwrap().reasoning.levels(),
            [Effort::Off, Effort::Low]
        );
        let plain = json!({ "id": "y", "supported_parameters": ["tools"] });
        assert_eq!(listed(&plain, None).unwrap().reasoning, Reasoning::None);

        let llama = json!({ "id": "/models/Qwen3.5-9B-Q4_K_M.gguf" });
        let m = listed(&llama, Some(16_384)).unwrap();
        assert_eq!(
            (m.name.as_str(), m.context_window, m.max_output),
            ("Qwen3.5-9B-Q4_K_M", Some(16_384), None)
        );
        assert_eq!(m.reasoning, Reasoning::Unknown);
        let vllm = json!({ "id": "qwen", "max_model_len": 32_768 });
        assert_eq!(listed(&vllm, None).unwrap().context_window, Some(32_768));
        let bare = listed(&json!({ "id": "z" }), None).unwrap();
        assert_eq!((bare.context_window, bare.max_output), (None, None));
        assert!(listed(&json!({ "name": "no id" }), None).is_none());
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
    fn an_image_a_tool_returned_follows_the_batch_as_the_users() {
        let body = body(&with_tool_image("m", false), &Compat::default()).unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["content"], "a.png: PNG image.");
        assert_eq!(msgs[3]["tool_call_id"], "c2");
        assert_eq!(msgs[4]["role"], "user");
        assert_eq!(
            msgs[4]["content"],
            json!([
                { "type": "text", "text": "Returned by tool call c1: a.png: PNG image." },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBO" } },
            ])
        );
        assert_eq!(msgs.len(), 5);
    }
}
