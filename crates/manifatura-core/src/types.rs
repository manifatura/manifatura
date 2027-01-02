//! Provider-neutral message and request types.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a text block of the model's is for (OpenAI's Responses API calls it the `phase`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Phase {
    /// An update while it works, before tool calls.
    Commentary,
    /// Its answer for the turn.
    FinalAnswer,
}

/// Who a message is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A harness notice inside the transcript (tool set or instruction changes). Providers send
    /// it as user-role text so the system prompt prefix stays cacheable.
    System,
    /// The person, or the app speaking for them.
    User,
    /// The model.
    Assistant,
    /// Tool results for the preceding assistant message.
    Tool,
}

/// Where non-text media bytes come from in [`Content::Media`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MediaSource {
    /// Base64-encoded bytes inline.
    Base64(String),
    /// A URL the provider can fetch directly (avoids storing large blobs in append-only logs).
    Url(String),
}

/// Media a tool returned with its text, such as the image a file holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Media {
    /// The MIME type, e.g. `image/png`.
    pub media_type: String,
    /// Where the bytes come from.
    pub source: MediaSource,
}

impl Media {
    /// Media of a type, from a source.
    pub fn new(media_type: impl Into<String>, source: MediaSource) -> Self {
        Self {
            media_type: media_type.into(),
            source,
        }
    }

    /// Inline base64-encoded media.
    pub fn base64(media_type: impl Into<String>, base64: impl Into<String>) -> Self {
        Self::new(media_type, MediaSource::Base64(base64.into()))
    }

    /// Whether it is an image.
    pub fn is_image(&self) -> bool {
        self.media_type.starts_with("image/")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
/// One block of a message.
#[non_exhaustive]
pub enum Content {
    /// Plain text.
    Text {
        /// The text.
        text: String,
        /// What the text is for, when the provider says: an update while the model works, or
        /// its final answer. Providers that distinguish them need it back on later requests.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<Phase>,
    },
    /// The model's reasoning before it answers.
    Thinking {
        /// The reasoning, as the model wrote it; empty when the provider keeps it hidden.
        text: String,
        /// What the provider needs back to accept the reasoning on a later request (a
        /// signature, encrypted reasoning); `None` when it gives nothing. Only the model that
        /// wrote it gets it back: see [`Native`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native: Option<Native>,
    },
    /// A call the model made.
    ToolCall {
        /// The call's id, which its result refers to.
        id: String,
        /// The tool's name.
        name: String,
        /// The input, as JSON.
        input: Value,
    },
    /// The result of a call, in a [`Role::Tool`] message.
    ToolResult {
        /// The id of the call this answers.
        call_id: String,
        /// What the tool returned, as the model sees it.
        output: String,
        /// Whether the call failed (or was denied).
        #[serde(default, skip_serializing_if = "is_false")]
        is_error: bool,
        /// What the tool returned besides text, which the model sees after the output.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        media: Vec<Media>,
    },
    /// Non-text media content (images, PDFs, audio clips).
    Media {
        /// The MIME type, e.g. `image/png`, `application/pdf`, `audio/wav`.
        media_type: String,
        /// Where the bytes come from.
        source: MediaSource,
    },
    /// The reasoning effort changed here, mid-conversation. The runtime puts one in a
    /// [`Role::System`] message of a request, right after the message the change followed, in
    /// the same place on every request; the session stores none. A provider that can change
    /// effort mid-conversation without losing its prompt cache sends it as such, asks for the
    /// first `from` at the start of the conversation, and sends `to` from here on; any other
    /// provider skips it, as [`ModelRequest::reasoning`] already holds the effort in force.
    EffortChange {
        /// The effort before; `None` for the model's default.
        from: Option<Effort>,
        /// The effort from here on; `None` for the model's default.
        to: Option<Effort>,
    },
}

/// Provider state that rides on a block, opaque to everything but the provider that wrote it:
/// a thinking block's signature, encrypted reasoning.
///
/// The runtime sets `origin` to the model that wrote it (the request's `model`, as
/// `provider/model-id` through a registry), and sends it back only to that model. Sent to
/// another model, the block keeps its readable text and loses this, and a block with neither
/// is left out. A provider builds one with [`Native::new`] and finds its data in `data`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Native {
    /// The model that wrote it; `None` until the runtime records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// The provider's data.
    pub data: Value,
}

impl Native {
    /// State a provider wrote, whose origin the runtime fills in.
    pub fn new(data: impl Into<Value>) -> Self {
        Self {
            origin: None,
            data: data.into(),
        }
    }

    /// The data as a string, for providers whose state is one.
    pub fn as_str(&self) -> Option<&str> {
        self.data.as_str()
    }
}

impl Content {
    /// A text block without a phase.
    pub fn text(text: impl Into<String>) -> Self {
        Content::Text {
            text: text.into(),
            phase: None,
        }
    }

    /// Inline base64-encoded media (images, PDFs, audio).
    pub fn media(media_type: impl Into<String>, base64: impl Into<String>) -> Self {
        Content::Media {
            media_type: media_type.into(),
            source: MediaSource::Base64(base64.into()),
        }
    }

    /// URL-referenced media (images, PDFs, audio).
    pub fn media_url(media_type: impl Into<String>, url: impl Into<String>) -> Self {
        Content::Media {
            media_type: media_type.into(),
            source: MediaSource::Url(url.into()),
        }
    }

    /// Inline base64-encoded image shorthand for [`Content::media`].
    pub fn image(media_type: impl Into<String>, base64: impl Into<String>) -> Self {
        Self::media(media_type, base64)
    }

    /// URL-referenced image shorthand for [`Content::media_url`].
    pub fn image_url(media_type: impl Into<String>, url: impl Into<String>) -> Self {
        Self::media_url(media_type, url)
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A message in the conversation: who it is from and its blocks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Who it is from.
    pub role: Role,
    /// Its blocks, in order.
    pub content: Vec<Content>,
}

impl Message {
    /// A message of any role and blocks.
    pub fn new(role: Role, content: Vec<Content>) -> Self {
        Self { role, content }
    }

    /// A user message of one text block.
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![Content::text(text)])
    }

    /// An assistant message of one text block.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(Role::Assistant, vec![Content::text(text)])
    }

    /// A [`Role::System`] note of one text block.
    pub fn system_note(text: impl Into<String>) -> Self {
        Self::new(Role::System, vec![Content::text(text)])
    }

    /// Concatenated text blocks.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for c in &self.content {
            if let Content::Text { text, .. } = c {
                out.push_str(text);
            }
        }
        out
    }

    /// The calls in this message, in order; empty when it makes none.
    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.content
            .iter()
            .filter_map(|c| match c {
                Content::ToolCall { id, name, input } => Some(ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                }),
                _ => None,
            })
            .collect()
    }
}

/// How providers present a [`Role::System`] note inside the conversation.
pub fn system_note_text(text: &str) -> String {
    format!("<system-notice>\n{text}\n</system-notice>")
}

/// A call the model made, as the loop and hooks handle it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// The call's id, unique in its message; its result refers to it.
    pub id: String,
    /// The tool's name.
    pub name: String,
    /// The input, as JSON.
    pub input: Value,
}

/// What the model is told about a tool. Build one with [`ToolSpec::new`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolSpec {
    /// The name the model calls it by.
    pub name: String,
    /// What it does, written for the model.
    pub description: String,
    /// JSON Schema for the tool input; always an object schema.
    pub input_schema: Value,
    /// How the model writes the input: a JSON object (the default) or free text.
    #[serde(default, skip_serializing_if = "ToolFormat::is_json")]
    pub format: ToolFormat,
}

impl ToolSpec {
    /// A tool whose input is a JSON object matching `input_schema`.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            format: ToolFormat::Json,
        }
    }

    /// A tool whose input is free text, constrained by `grammar` if given. Its `input_schema`
    /// is an object with one string field, `input` ([`TEXT_INPUT`]).
    pub fn text(
        name: impl Into<String>,
        description: impl Into<String>,
        grammar: Option<Grammar>,
    ) -> Self {
        Self {
            format: ToolFormat::Text { grammar },
            ..Self::new(name, description, text_input_schema())
        }
    }
}

/// The field a text tool's input arrives in: `{"input": "…"}`.
pub const TEXT_INPUT: &str = "input";

/// The input schema of a text tool: an object with one required string field, `input`.
pub fn text_input_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": { TEXT_INPUT: { "type": "string" } },
        "required": [TEXT_INPUT],
        "additionalProperties": false,
    })
}

/// How the model writes a tool's input.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolFormat {
    /// A JSON object matching the tool's `input_schema`.
    #[default]
    Json,
    /// Free text, such as a patch, optionally constrained by a grammar. A provider that
    /// supports free-form tools (OpenAI's Responses API) lets the model write the text raw;
    /// the others offer the tool's `input_schema`, an object with one string field. Either
    /// way, the call reaches hooks and the tool as `{"input": text}`.
    Text {
        /// The grammar the text must follow, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grammar: Option<Grammar>,
    },
}

impl ToolFormat {
    /// Whether it is [`ToolFormat::Json`].
    pub fn is_json(&self) -> bool {
        *self == ToolFormat::Json
    }

    /// Whether it is [`ToolFormat::Text`].
    pub fn is_text(&self) -> bool {
        matches!(self, ToolFormat::Text { .. })
    }
}

/// A grammar for a text tool's input, which a provider that supports it enforces while the
/// model writes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grammar {
    /// The grammar's notation.
    pub syntax: GrammarSyntax,
    /// The grammar itself.
    pub definition: String,
}

impl Grammar {
    /// A [Lark](https://lark-parser.readthedocs.io) grammar.
    pub fn lark(definition: impl Into<String>) -> Self {
        Self {
            syntax: GrammarSyntax::Lark,
            definition: definition.into(),
        }
    }

    /// A regular expression the whole input must match.
    pub fn regex(definition: impl Into<String>) -> Self {
        Self {
            syntax: GrammarSyntax::Regex,
            definition: definition.into(),
        }
    }
}

/// A grammar's notation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum GrammarSyntax {
    /// Lark.
    Lark,
    /// A regular expression.
    Regex,
}

impl GrammarSyntax {
    /// The name providers use: `lark` or `regex`.
    pub fn as_str(self) -> &'static str {
        match self {
            GrammarSyntax::Lark => "lark",
            GrammarSyntax::Regex => "regex",
        }
    }
}

/// Tokens a model call used, as the provider reports them; zeros when it reports none. The
/// fields past the token counts are filled only from what the provider reports: manifatura
/// prices nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens processed afresh, not counting those read from or written to a cache.
    pub input: u64,
    /// Output tokens, reasoning included.
    pub output: u64,
    /// Input tokens read from the provider's prompt cache.
    #[serde(default)]
    pub cache_read: u64,
    /// Input tokens written to the provider's prompt cache.
    #[serde(default)]
    pub cache_write: u64,
    /// The part of `cache_write` kept for the provider's longer lifetime (Anthropic's one hour),
    /// which costs more.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_long: u64,
    /// What the provider says the call cost, in picodollars (millionths of a millionth of a US
    /// dollar); `None` when it says nothing. A reported zero is a free call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<u64>,
    /// The service tier the provider says the call ran at, as it names it: `fast` (Anthropic's
    /// fast mode), `priority`, `flex`, `default`, … `None` when it says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl std::ops::AddAssign for Usage {
    /// Adds up the tokens and the costs reported (a sum of the calls that reported one), and keeps
    /// a tier only while every call ran at it.
    fn add_assign(&mut self, o: Self) {
        let first = *self == Self::default();
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.cache_write_long += o.cache_write_long;
        self.cost = match (self.cost, o.cost) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        };
        self.tier = if first || self.tier == o.tier {
            o.tier
        } else {
            None
        };
    }
}

/// How long a model call took, measured from sending the request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timing {
    /// Milliseconds until the first token streamed (text, reasoning or a tool call); `None` when
    /// none did before the response ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    /// Milliseconds until the response ended.
    pub total_ms: u64,
}

/// One model call: the model the request named, what it used, how long it took and why it
/// stopped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCall {
    /// The model called, as the request named it.
    pub model: String,
    /// What it used.
    pub usage: Usage,
    /// How long it took.
    pub timing: Timing,
    /// Why the model stopped, as the provider said: a reply cut off at the output limit is
    /// [`StopReason::Length`].
    pub stop: StopReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// How much the model reasons before it answers, from the least. A request that names none
/// leaves it to the model's own default; a model's [`Reasoning`](crate::Reasoning) says which
/// levels it takes.
#[non_exhaustive]
pub enum Effort {
    /// Ask the model not to reason, where the API allows it.
    Off,
    /// A little.
    Low,
    /// Some.
    Medium,
    /// Much.
    High,
    /// More than high, where the model has it.
    #[serde(rename = "xhigh")]
    XHigh,
    /// As much as the model's usual reasoning allows, where it has it.
    Max,
    /// Beyond max, where the model has it.
    Ultra,
}

/// A session's choice of effort: the model's own default, or a level. Stored as `null` and
/// the level's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "Option<Effort>", into = "Option<Effort>")]
pub enum EffortChoice {
    /// No effort sent: the model reasons at its default.
    Default,
    /// This level.
    Set(Effort),
}

impl From<Option<Effort>> for EffortChoice {
    fn from(effort: Option<Effort>) -> Self {
        effort.map_or(EffortChoice::Default, EffortChoice::Set)
    }
}

impl From<EffortChoice> for Option<Effort> {
    fn from(choice: EffortChoice) -> Self {
        match choice {
            EffortChoice::Default => None,
            EffortChoice::Set(effort) => Some(effort),
        }
    }
}

impl Effort {
    /// Every level, from none to the most.
    pub const ALL: [Effort; 7] = [
        Effort::Off,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
        Effort::Max,
        Effort::Ultra,
    ];

    /// The name OpenAI-style APIs use: `none`, `low`, `medium`, `high`, `xhigh`, `max` or `ultra`.
    /// Not every model has every level; a provider's model list says which it has.
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Off => "none",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
            Effort::Ultra => "ultra",
        }
    }

    /// The level named `name`, as [`as_str`](Self::as_str) writes it (`off` for none too), in any case.
    pub fn parse(name: &str) -> Option<Effort> {
        let name = name.trim().to_ascii_lowercase();
        if name == "off" {
            return Some(Effort::Off);
        }
        Effort::ALL.into_iter().find(|e| e.as_str() == name)
    }
}

/// Whether the model may call the tools offered in a request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolChoice {
    /// The model decides: what a provider does when it is told nothing.
    #[default]
    Auto,
    /// No tool calls: the model answers in text. The tools are still declared, so a provider's
    /// cached prompt prefix still matches.
    Off,
}

impl ToolChoice {
    /// The name OpenAI-compatible APIs use: `auto` or `none`.
    pub fn as_str(self) -> &'static str {
        match self {
            ToolChoice::Auto => "auto",
            ToolChoice::Off => "none",
        }
    }

    /// Whether it is [`ToolChoice::Auto`], which a provider need not send.
    pub fn is_auto(&self) -> bool {
        *self == ToolChoice::Auto
    }
}

/// Structured output format requested from the model ([`ModelRequest::output`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum OutputFormat {
    /// Ask the model to reply with any valid JSON object.
    JsonObject,
    /// Ask the model to reply with JSON matching `schema`.
    JsonSchema {
        /// Schema identifier (required by OpenAI Chat and Responses APIs).
        name: String,
        /// JSON Schema describing the expected output.
        schema: Value,
        /// Ask the provider to enforce the schema, where it can. The provider puts the schema in
        /// the form its API asks for. OpenAI takes one it can't enforce as guidance; Anthropic
        /// enforces every schema, whatever this says, and one it can't fails with
        /// [`ErrorKind::InvalidRequest`].
        #[serde(default)]
        strict: bool,
    },
}

impl OutputFormat {
    /// A strict JSON Schema output format named `name`.
    pub fn json_schema(name: impl Into<String>, schema: Value) -> Self {
        Self::JsonSchema {
            name: name.into(),
            schema,
            strict: true,
        }
    }

    /// Sets whether strict schema adherence is requested (no-op for [`OutputFormat::JsonObject`]).
    pub fn strict(mut self, strict: bool) -> Self {
        if let Self::JsonSchema { strict: s, .. } = &mut self {
            *s = strict;
        }
        self
    }
}

/// One model call, as a provider receives it.
///
/// Build one with [`ModelRequest::new`] and the setters for what the call uses, so a call
/// without tools never mentions them. The fields are public: providers read them, hooks change
/// them, and a value that is already an `Option` (an agent's output limit, say) is assigned to
/// its field directly.
///
/// ```
/// use manifatura_core::{Effort, Message, ModelRequest};
///
/// let req = ModelRequest::new("local/model", vec![Message::user("Summarise this.")])
///     .system("You write short summaries.")
///     .max_tokens(512)
///     .reasoning(Effort::Off);
/// assert!(req.tools.is_empty());
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ModelRequest {
    /// Model id. Through `manifatura-providers`' `Models` this is `provider/model-id`; a
    /// concrete provider receives only the model id.
    pub model: String,
    /// The system prompt; empty for none.
    pub system: String,
    /// The conversation so far, oldest first.
    pub messages: Vec<Message>,
    /// The tools offered for this call; deferred tools are not among them.
    pub tools: Vec<ToolSpec>,
    /// The most output tokens to produce; `None` leaves it to the provider.
    pub max_tokens: Option<u32>,
    /// How much to reason; `None` leaves it to the model.
    pub reasoning: Option<Effort>,
    /// Whether the model may call the tools. A [`Request`](crate::hook::Request) hook sets it
    /// for one call; a provider that cannot keep a model from calling tools may ignore it.
    #[serde(default, skip_serializing_if = "ToolChoice::is_auto")]
    pub tool_choice: ToolChoice,
    /// Structured output constraint for this call; `None` requests ordinary text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputFormat>,
}

impl ModelRequest {
    /// A request for `model` with this conversation: no system prompt, no tools, and output
    /// length and reasoning left to the provider.
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            system: String::new(),
            messages,
            tools: Vec::new(),
            max_tokens: None,
            reasoning: None,
            tool_choice: ToolChoice::Auto,
            output: None,
        }
    }

    /// The system prompt.
    pub fn system(mut self, text: impl Into<String>) -> Self {
        self.system = text.into();
        self
    }

    /// The tools offered.
    pub fn tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }

    /// The most output tokens to produce.
    pub fn max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = Some(n);
        self
    }

    /// How much to reason.
    pub fn reasoning(mut self, effort: Effort) -> Self {
        self.reasoning = Some(effort);
        self
    }

    /// Whether the model may call the tools.
    pub fn tool_choice(mut self, choice: ToolChoice) -> Self {
        self.tool_choice = choice;
        self
    }

    /// Constrains the model's reply to a structured [`OutputFormat`].
    pub fn output(mut self, format: OutputFormat) -> Self {
        self.output = Some(format);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// What kind of failure a model call had.
#[non_exhaustive]
pub enum ErrorKind {
    /// The request did not fit the model's context window. A `ModelError` hook may compact and
    /// retry.
    ContextOverflow,
    /// The key is missing, wrong or not allowed this model.
    Auth,
    /// Too many requests; trying later may work.
    RateLimited,
    /// The provider failed on its side.
    Server,
    /// The provider could not be reached, or the connection broke.
    Network,
    /// The provider rejected the request as malformed.
    InvalidRequest,
    /// The reply reached the output token limit in the middle of a tool call, so the call is
    /// incomplete and nothing of the reply is run or recorded. A `ModelError` hook may raise
    /// `max_tokens` (in a `Request` hook) and retry.
    OutputLimit,
    /// Anything else.
    Other,
}

/// A failed model call: its kind, the provider's message, and how long the provider asked to
/// wait before trying again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ProviderError {
    /// What kind of failure it was.
    pub kind: ErrorKind,
    /// What the provider said, for people.
    pub message: String,
    /// The wait the provider asked for before another try (`retry-after`), if it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<std::time::Duration>,
}

impl ProviderError {
    /// A failure of `kind`, with the provider's `message`.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after: None,
        }
    }

    /// With the wait the provider asked for before another try.
    pub fn retry_after(mut self, wait: std::time::Duration) -> Self {
        self.retry_after = Some(wait);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Why the model stopped.
#[non_exhaustive]
pub enum StopReason {
    /// It finished its message.
    Stop,
    /// It stopped to have its tool calls run.
    ToolUse,
    /// The output token limit cut the message off.
    Length,
    /// The call was aborted; the message holds what arrived before.
    Aborted,
    /// The call failed.
    Error(ProviderError),
}

/// What a model call produced.
#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    /// The assistant message; empty when the call failed.
    pub message: Message,
    /// Why the model stopped.
    pub stop: StopReason,
    /// The tokens the call used.
    pub usage: Usage,
}

impl Response {
    /// A failed call: an empty message and [`StopReason::Error`].
    pub fn error(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self::failed(ProviderError::new(kind, message))
    }

    /// A failed call with `error` as it is, its `retry_after` included.
    pub fn failed(error: ProviderError) -> Self {
        Self {
            message: Message::new(Role::Assistant, Vec::new()),
            stop: StopReason::Error(error),
            usage: Usage::default(),
        }
    }
}

/// One item of a provider stream. Every stream ends with exactly one [`StreamEvent::Done`];
/// failures are reported there as [`StopReason::Error`], never as a stream error.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum StreamEvent {
    /// A message of the answer began; its text follows as [`StreamEvent::TextDelta`]s. `phase` says what it is
    /// for, when the provider says (OpenAI's Responses API does).
    MessageStarted {
        /// A progress update or the final answer.
        phase: Option<Phase>,
    },
    /// More of the answer's text.
    TextDelta(String),
    /// More of the model's reasoning.
    ReasoningDelta(String),
    /// The model began a tool call; its input follows in the final response.
    ToolCallStarted {
        /// The call's id.
        id: String,
        /// The tool's name.
        name: String,
    },
    /// The call ended, with its complete response.
    Done(Response),
}

#[cfg(test)]
mod usage_tests {
    use super::Usage;

    #[test]
    fn usage_adds_up_the_costs_reported_and_keeps_a_tier_all_calls_share() {
        let call = |cost: Option<u64>, tier: Option<&str>| Usage {
            input: 1,
            cost,
            tier: tier.map(str::to_owned),
            ..Usage::default()
        };
        let mut total = Usage::default();
        total += call(Some(5), Some("fast"));
        total += call(None, Some("fast"));
        total += call(Some(7), Some("fast"));
        assert_eq!(
            (total.input, total.cost, total.tier.as_deref()),
            (3, Some(12), Some("fast"))
        );
        total += call(None, Some("priority"));
        assert_eq!(total.tier, None);
        let mut none = Usage::default();
        none += call(None, None);
        assert_eq!(none.cost, None);
    }
}
