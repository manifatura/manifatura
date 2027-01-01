//! Tools: a cloneable [`Tool`] handle, typed construction without macros, and the
//! per-call [`ToolCx`].

use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::agent::Agent;
use crate::env::Env;
use crate::provider::Abort;
use crate::record::{Lineage, Origin, SessionId};
use crate::runner::{Runner, ToolRunner};
use crate::runtime::{Inherit, Runtime, Session, open_child};
use crate::types::{Grammar, Media, TEXT_INPUT, ToolSpec};

/// What a tool hands back to the model (flue's `{output, terminate}` envelope).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
pub struct ToolResult {
    /// What the model reads.
    pub output: String,
    /// Whether the call failed. The model sees the output either way.
    pub is_error: bool,
    /// End the turn after this tool batch instead of asking the model again.
    pub terminate: bool,
    /// What the model sees besides the output, such as an image; see
    /// [`with_media`](Self::with_media).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<Media>,
}

impl ToolResult {
    /// A successful result.
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: false,
            terminate: false,
            media: Vec::new(),
        }
    }

    /// A failed result; `output` says why.
    pub fn error(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
            terminate: false,
            media: Vec::new(),
        }
    }

    /// The result with `media` the model sees after the output. Name it in the output: the
    /// model gets no other name for it, and tells several apart by that.
    ///
    /// The session keeps it, and sends it on every later request, so keep an image within what
    /// providers take: at most 2000 pixels a side and 4.5 MB of base64 fits all built-in ones.
    /// A model whose [`ModelInfo`](crate::ModelInfo) says it reads no images gets a note in
    /// an image's place.
    pub fn with_media(mut self, media: Media) -> Self {
        self.media.push(media);
        self
    }

    /// The result, ending the turn after this tool batch.
    pub fn terminate(mut self) -> Self {
        self.terminate = true;
        self
    }
}

/// Why a tool call has no result of its tool's own. The model reads none of it: the agent's
/// [`ToolResult`](crate::hook::ToolResult) hooks decide what it reads in its place, and a
/// failure no hook answers reaches the model as an error result with no text.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolFailure {
    /// No tool by that name. `known`: every tool the model could call.
    Unknown {
        /// The tools the call was looked up in.
        known: Vec<String>,
    },
    /// The input doesn't fit the tool: not a JSON object, not text for a text tool, or not the
    /// tool's input type.
    InvalidInput {
        /// The parser's message, when there is one.
        error: Option<String>,
    },
    /// Whatever runs the call refused it, such as a [`ToolRunner`](crate::ToolRunner) that
    /// asks first.
    Denied {
        /// The reason the hook gave, as it gave it.
        reason: String,
    },
    /// The tool panicked.
    Panicked {
        /// The panic's message.
        message: String,
    },
    /// The tool's output couldn't be serialised.
    Output {
        /// The serialiser's message.
        error: String,
    },
    /// The call never finished: still running when
    /// [`Agent::abort_grace`](crate::Agent::abort_grace) ran out, or no result was recorded
    /// before the process stopped.
    Interrupted,
    /// The call hasn't settled, and the turn pauses here: a runner or the tool can't answer
    /// yet, such as while a person decides. The other calls of the batch finish and no later
    /// one starts; no `ToolResult` hook runs for this call, the batch isn't recorded, and the
    /// turn ends [`Suspended`](crate::TurnOutcome::Suspended) with this `kind` and `data`.
    Suspended {
        /// What it waits for, in the terms of whoever suspended it.
        #[serde(rename = "suspend_kind")]
        kind: String,
        /// What it needs to go on.
        data: Value,
    },
}

impl std::fmt::Display for ToolFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown { known } => write!(f, "unknown tool (known: {})", known.join(", ")),
            Self::InvalidInput { error: Some(e) } => write!(f, "invalid input: {e}"),
            Self::InvalidInput { error: None } => f.write_str("invalid input"),
            Self::Denied { reason } => write!(f, "denied: {reason}"),
            Self::Panicked { message } => write!(f, "the tool panicked: {message}"),
            Self::Output { error } => write!(f, "could not serialise the output: {error}"),
            Self::Interrupted => f.write_str("interrupted before it finished"),
            Self::Suspended { kind, .. } => write!(f, "suspended: {kind}"),
        }
    }
}

impl std::error::Error for ToolFailure {}

/// What a tool call came to: its tool's result, or why there is none.
pub type ToolOutcome = Result<ToolResult, ToolFailure>;

/// A tool failure. Any `std::error::Error` converts into it, so `?` works inside tools.
#[derive(Debug)]
pub struct ToolError(String);

impl ToolError {
    /// A failure described by `message`.
    pub fn msg(message: impl std::fmt::Display) -> Self {
        Self(message.to_string())
    }
}

impl<E: std::error::Error> From<E> for ToolError {
    fn from(e: E) -> Self {
        Self(e.to_string())
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Values a typed tool may return. Strings pass through verbatim; wrap structs in [`Json`].
pub trait IntoToolResult {
    /// The value as a tool result, or why it can't be one.
    fn into_tool_result(self) -> ToolOutcome;
}

impl IntoToolResult for ToolResult {
    fn into_tool_result(self) -> ToolOutcome {
        Ok(self)
    }
}
/// What another tool did, passed on as it is: for a tool that wraps another and returns its
/// [`ToolOutcome`], failures included.
///
/// ```
/// # use manifatura_core::{Tool, ToolCx, ToolError};
/// # fn wrap(inner: Tool) -> Tool {
/// Tool::new("patch", "Applies a patch.").run_text(move |text: String, cx: ToolCx| {
///     let inner = inner.clone();
///     async move { Ok::<_, ToolError>(inner.call(text.into(), cx).await) }
/// })
/// # }
/// ```
impl<T: IntoToolResult> IntoToolResult for Result<T, ToolFailure> {
    fn into_tool_result(self) -> ToolOutcome {
        self.and_then(IntoToolResult::into_tool_result)
    }
}

impl IntoToolResult for String {
    fn into_tool_result(self) -> ToolOutcome {
        Ok(ToolResult::ok(self))
    }
}
impl IntoToolResult for &str {
    fn into_tool_result(self) -> ToolOutcome {
        Ok(ToolResult::ok(self))
    }
}
/// A successful result with no text.
impl IntoToolResult for () {
    fn into_tool_result(self) -> ToolOutcome {
        Ok(ToolResult::ok(""))
    }
}
impl IntoToolResult for Value {
    fn into_tool_result(self) -> ToolOutcome {
        Ok(match self {
            Value::String(s) => ToolResult::ok(s),
            v => ToolResult::ok(v.to_string()),
        })
    }
}

/// Serialises any value as the tool output.
#[derive(Clone, Debug)]
pub struct Json<T>(pub T);

impl<T: Serialize> IntoToolResult for Json<T> {
    fn into_tool_result(self) -> ToolOutcome {
        match serde_json::to_value(&self.0) {
            Ok(v) => v.into_tool_result(),
            Err(e) => Err(ToolFailure::Output {
                error: e.to_string(),
            }),
        }
    }
}

/// The untyped tool interface. Most tools are built with [`Tool::new`] instead.
#[async_trait]
pub trait ToolHandler: Send + Sync + 'static {
    /// Runs the tool on `input`: its result, or why there is none.
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome;
}

/// A cloneable tool handle: a spec plus a handler.
#[derive(Clone)]
pub struct Tool(Arc<ToolInner>);

struct ToolInner {
    spec: ToolSpec,
    flags: Flags,
    handler: Arc<dyn ToolHandler>,
}

#[derive(Clone, Debug, Default)]
struct Flags {
    remote: Option<(String, String)>,
    sequential: bool,
    deferred: bool,
    /// Results stay relevant for the rest of the task, so compaction keeps them whole.
    keep_results: bool,
    /// Guidance for the system prompt on when and how to use the tool.
    guideline: Option<String>,
}

impl Tool {
    /// Attach the registered server and original tool name, independent of the model-facing alias.
    pub fn with_remote_origin(&self, server: &str, tool: &str) -> Tool {
        self.with_flags(|flags| flags.remote = Some((server.into(), tool.into())))
    }

    /// The registered server and original name of a remote tool.
    pub fn remote_origin(&self) -> Option<(&str, &str)> {
        self.0
            .flags
            .remote
            .as_ref()
            .map(|(s, t)| (s.as_str(), t.as_str()))
    }

    /// Starts a tool definition; finish it with [`ToolBuilder::run`], [`ToolBuilder::run_json`]
    /// or [`ToolBuilder::run_text`].
    #[allow(clippy::new_ret_no_self)]
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> ToolBuilder {
        ToolBuilder {
            name: name.into(),
            description: description.into(),
            flags: Flags::default(),
            grammar: None,
        }
    }

    /// A tool from a spec and an untyped handler, such as one an MCP server describes.
    pub fn from_handler(spec: ToolSpec, handler: impl ToolHandler) -> Self {
        Self(Arc::new(ToolInner {
            spec,
            flags: Flags::default(),
            handler: Arc::new(handler),
        }))
    }

    /// The same tool, with its flags changed by `f`.
    fn with_flags(&self, f: impl FnOnce(&mut Flags)) -> Tool {
        let mut flags = self.0.flags.clone();
        f(&mut flags);
        Tool(Arc::new(ToolInner {
            spec: self.0.spec.clone(),
            flags,
            handler: self.0.handler.clone(),
        }))
    }

    /// The same tool, sequential or not (see [`ToolBuilder::sequential`]).
    pub fn with_sequential(&self, sequential: bool) -> Tool {
        self.with_flags(|f| f.sequential = sequential)
    }

    /// The same tool, deferred or not (see [`ToolBuilder::deferred`]).
    pub fn with_deferred(&self, deferred: bool) -> Tool {
        self.with_flags(|f| f.deferred = deferred)
    }

    /// The same tool, with its results kept whole or not (see [`ToolBuilder::keep_results`]).
    pub fn with_keep_results(&self, keep: bool) -> Tool {
        self.with_flags(|f| f.keep_results = keep)
    }

    /// The same tool with other prompt guidance (see [`ToolBuilder::guideline`]).
    pub fn with_guideline(&self, text: impl Into<String>) -> Tool {
        let text = text.into();
        self.with_flags(|f| f.guideline = Some(text))
    }

    /// Whether the tool is left out of what the model is offered (see
    /// [`ToolBuilder::deferred`]).
    pub fn is_deferred(&self) -> bool {
        self.0.flags.deferred
    }

    /// Whether the tool's results stay relevant for the rest of the task (see
    /// [`ToolBuilder::keep_results`]).
    pub fn keeps_results(&self) -> bool {
        self.0.flags.keep_results
    }

    /// Guidance for the system prompt, if the tool has any. The loop does not send it; an app
    /// that builds its prompt from the agent's tools does (`kit::context::SystemPrompt::tools`).
    pub fn guideline(&self) -> Option<&str> {
        self.0.flags.guideline.as_deref()
    }

    /// The name, description and input schema the model sees.
    pub fn spec(&self) -> &ToolSpec {
        &self.0.spec
    }

    /// The name the model calls the tool by.
    pub fn name(&self) -> &str {
        &self.0.spec.name
    }

    /// Sequential tools never run concurrently with other calls in the same batch.
    pub fn is_sequential(&self) -> bool {
        self.0.flags.sequential
    }

    /// Runs the tool on `input`, outside the loop: tests, or a tool that calls another.
    pub async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        self.0.handler.call(input, cx).await
    }
}

impl AsRef<Tool> for Tool {
    fn as_ref(&self) -> &Tool {
        self
    }
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Tool").field(&self.0.spec.name).finish()
    }
}

/// A tool being defined: started with [`Tool::new`], finished with [`run`](Self::run),
/// [`run_json`](Self::run_json) or [`run_text`](Self::run_text).
#[derive(Debug)]
pub struct ToolBuilder {
    name: String,
    description: String,
    flags: Flags,
    grammar: Option<Grammar>,
}

impl ToolBuilder {
    /// Never run alongside other calls of the same batch: the batch waits for it, and it for
    /// the batch.
    pub fn sequential(mut self) -> Self {
        self.flags.sequential = true;
        self
    }

    /// Not offered to the model, but runnable when a call names it (e.g. through
    /// `kit::catalog`, which adds tools to find and run deferred ones).
    pub fn deferred(mut self) -> Self {
        self.flags.deferred = true;
        self
    }

    /// Its results stay relevant for the rest of the task (instructions, a plan, a spec), so
    /// hooks that shorten old tool results, such as `kit::compaction::trim_results`, leave
    /// them whole. The loop itself does nothing with the flag.
    pub fn keep_results(mut self) -> Self {
        self.flags.keep_results = true;
        self
    }

    /// A line for the system prompt on when and how to use the tool, beyond its description
    /// (e.g. "Read a file before you edit it.").
    pub fn guideline(mut self, text: impl Into<String>) -> Self {
        self.flags.guideline = Some(text.into());
        self
    }

    /// The grammar a text tool's input follows (see [`run_text`](Self::run_text)). A provider
    /// that supports grammars makes the model's text follow it; the tool still gets whatever
    /// text arrives, so it checks its input as any tool does. Ignored by `run` and `run_json`.
    pub fn grammar(mut self, grammar: Grammar) -> Self {
        self.grammar = Some(grammar);
        self
    }

    /// A text tool: the model writes its input as free text (a patch, a script) instead of a
    /// JSON object, and `f` gets that text. Its [`ToolFormat`](crate::ToolFormat) is `Text`, with the grammar
    /// from [`grammar`](Self::grammar), so OpenAI's Responses API offers it as a free-form
    /// tool; other providers offer an object with one string field, `input`. Calls reach
    /// hooks as `{"input": text}`; a bare JSON string is taken as the text too.
    pub fn run_text<O, F, Fut>(self, f: F) -> Tool
    where
        O: IntoToolResult + 'static,
        F: Fn(String, ToolCx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<O, ToolError>> + Send + 'static,
    {
        let grammar = self.grammar.clone();
        let spec = ToolSpec::text(self.name.clone(), self.description.clone(), grammar);
        self.finish(spec, Text { f, _p: PhantomData })
    }

    /// A typed tool: the input schema comes from `I`'s `JsonSchema`, and the input is
    /// deserialised before `f` runs (a mismatch becomes a tool error the model can fix).
    pub fn run<I, O, F, Fut>(self, f: F) -> Tool
    where
        I: DeserializeOwned + JsonSchema + Send + 'static,
        O: IntoToolResult + 'static,
        F: Fn(I, ToolCx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<O, ToolError>> + Send + 'static,
    {
        let spec = ToolSpec::new(
            self.name.clone(),
            self.description.clone(),
            schema_for::<I>(),
        );
        self.finish(spec, Typed { f, _p: PhantomData })
    }

    /// An untyped tool with a hand-written JSON Schema.
    pub fn run_json<O, F, Fut>(self, input_schema: Value, f: F) -> Tool
    where
        O: IntoToolResult + 'static,
        F: Fn(Value, ToolCx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<O, ToolError>> + Send + 'static,
    {
        let spec = ToolSpec::new(self.name.clone(), self.description.clone(), input_schema);
        self.finish(spec, Untyped { f, _p: PhantomData })
    }

    fn finish(self, spec: ToolSpec, handler: impl ToolHandler) -> Tool {
        Tool(Arc::new(ToolInner {
            spec,
            flags: self.flags,
            handler: Arc::new(handler),
        }))
    }
}

/// A JSON Schema for `T` with subschemas inlined and metadata keys removed, which small and
/// local models handle better than `$ref`s.
pub fn schema_for<T: JsonSchema>() -> Value {
    let generator = schemars::generate::SchemaSettings::draft2020_12()
        .with(|s| s.inline_subschemas = true)
        .into_generator();
    let mut v = generator.into_root_schema_for::<T>().to_value();
    if let Some(o) = v.as_object_mut() {
        o.remove("$schema");
        o.remove("title");
    }
    v
}

struct Typed<I, O, F> {
    f: F,
    _p: PhantomData<fn(I) -> O>,
}

#[async_trait]
impl<I, O, F, Fut> ToolHandler for Typed<I, O, F>
where
    I: DeserializeOwned + Send + 'static,
    O: IntoToolResult + 'static,
    F: Fn(I, ToolCx) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<O, ToolError>> + Send + 'static,
{
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        let input: I = match serde_json::from_value(input) {
            Ok(i) => i,
            Err(e) => {
                return Err(ToolFailure::InvalidInput {
                    error: Some(e.to_string()),
                });
            }
        };
        match (self.f)(input, cx).await {
            Ok(o) => o.into_tool_result(),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

struct Untyped<O, F> {
    f: F,
    _p: PhantomData<fn() -> O>,
}

#[async_trait]
impl<O, F, Fut> ToolHandler for Untyped<O, F>
where
    O: IntoToolResult + 'static,
    F: Fn(Value, ToolCx) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<O, ToolError>> + Send + 'static,
{
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        match (self.f)(input, cx).await {
            Ok(o) => o.into_tool_result(),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

struct Text<O, F> {
    f: F,
    _p: PhantomData<fn() -> O>,
}

#[async_trait]
impl<O, F, Fut> ToolHandler for Text<O, F>
where
    O: IntoToolResult + 'static,
    F: Fn(String, ToolCx) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<O, ToolError>> + Send + 'static,
{
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        let text = match input {
            Value::String(s) => s,
            Value::Object(mut o) => match o.remove(TEXT_INPUT) {
                Some(Value::String(s)) => s,
                _ => return Err(ToolFailure::InvalidInput { error: None }),
            },
            _ => return Err(ToolFailure::InvalidInput { error: None }),
        };
        match (self.f)(text, cx).await {
            Ok(o) => o.into_tool_result(),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

/// State writes buffered by one tool call.
pub(crate) type Writes = Arc<Mutex<Vec<(String, Value)>>>;

/// Per-call context handed to a tool.
#[derive(Clone)]
pub struct ToolCx {
    pub(crate) call_id: String,
    pub(crate) session: SessionId,
    pub(crate) abort: Abort,
    pub(crate) state: Arc<BTreeMap<String, Value>>,
    pub(crate) writes: Writes,
    pub(crate) custom: Writes,
    pub(crate) log: Arc<dyn Fn(String) + Send + Sync>,
    pub(crate) env: Arc<dyn Env>,
    pub(crate) runtime: Runtime,
    pub(crate) agent: Agent,
    /// The lineage of the session the call runs in.
    pub(crate) lineage: Option<Lineage>,
    pub(crate) turn: Option<String>,
    /// The entry of the assistant message the call came from; none when detached.
    pub(crate) message_entry: Option<String>,
    /// How the session runs its calls; none when it invokes them directly.
    pub(crate) runner: Option<Runner>,
    /// The session's hooks, for the events a tool runs them for; none when detached.
    pub(crate) hooks: Option<crate::hooks::HookCx>,
    /// Milliseconds spent waiting on those hooks, left out of the call's run time.
    pub(crate) waited: Arc<std::sync::atomic::AtomicU64>,
}

impl std::fmt::Debug for ToolCx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCx")
            .field("call_id", &self.call_id)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl ToolCx {
    /// A context for calling a tool outside a session, e.g. in unit tests.
    pub fn detached(call_id: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            session: SessionId::from("detached"),
            abort: Abort::new(),
            state: Arc::default(),
            writes: Arc::default(),
            custom: Arc::default(),
            log: Arc::new(|_| {}),
            env: crate::env::no_env_arc(),
            runtime: Runtime::builder().build(),
            agent: Agent::new(""),
            lineage: None,
            turn: None,
            message_entry: None,
            runner: None,
            hooks: None,
            waited: Arc::default(),
        }
    }

    /// Runs the hooks for `event` in the call's session and gives their answer, as
    /// [`HookCx::run`](crate::HookCx::run) does. Detached, no hook runs. The time it takes,
    /// such as a person answering, is not counted in the call's run time.
    pub async fn run<E: crate::hook::HookEvent>(&self, event: E) -> E::Out {
        let Some(cx) = &self.hooks else {
            return event.finish();
        };
        let started = std::time::Instant::now();
        let out = cx.run(event).await;
        self.waited.fetch_add(
            started.elapsed().as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        out
    }

    /// Replaces the env, e.g. for calling a tool directly in tests.
    pub fn with_env(mut self, env: Arc<dyn Env>) -> Self {
        self.env = env;
        self
    }

    /// The environment this tool acts in.
    pub fn env(&self) -> &Arc<dyn Env> {
        &self.env
    }

    /// The id of the entry holding the assistant message the call came from: with the call id,
    /// it tells one batch of calls from another, such as the same call ids in two turns. `None`
    /// when detached.
    pub fn message_entry(&self) -> Option<&str> {
        self.message_entry.as_deref()
    }

    /// The runner the session's calls run through ([`ToolRunner`]), if it is an `R`
    /// or wraps one ([`ToolRunner::inner`]).
    pub fn runner<R: ToolRunner>(&self) -> Option<&R> {
        self.runner.as_ref().and_then(Runner::get)
    }

    /// The id of the call being answered.
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// The session the call belongs to.
    pub fn session_id(&self) -> &SessionId {
        &self.session
    }

    /// The runtime the session belongs to, e.g. for a tool that opens a session of its own.
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// The agent of the session the call runs in, e.g. for a tool that opens a session like it.
    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    /// Fires when the turn is aborted; long-running tools should stop early.
    pub fn abort(&self) -> &Abort {
        &self.abort
    }

    /// Opens a new session started by this call, running `agent`: a child, as
    /// [`Session::child`](crate::Session::child) describes, whose lineage names this call. Its
    /// turns are aborted when this turn is.
    ///
    /// The call waits for what it awaits: a child prompted here holds the tool batch until it
    /// replies. The child is stored like any session, and its events go to its own
    /// subscribers, not this session's.
    pub fn child(&self, agent: &Agent, id: SessionId) -> Session {
        open_child(
            self.runtime.inner(),
            &self.session,
            self.lineage.clone(),
            agent,
            id,
            Origin::Tool {
                call: self.call_id.clone(),
            },
            self.turn.clone(),
            Some(self.abort.clone()),
            Inherit {
                env: self.env.clone(),
                runner: self.runner.clone(),
            },
        )
    }

    /// Where the session the call runs in comes from, when another session started it.
    pub fn lineage(&self) -> Option<&Lineage> {
        self.lineage.as_ref()
    }

    /// The top-level session the call's session descends from: that session itself when no
    /// other session started it.
    pub fn root(&self) -> &SessionId {
        self.lineage.as_ref().map_or(&self.session, |l| &l.root)
    }

    /// Reads session state. Sees this call's own writes, and otherwise the state as it was
    /// when the tool batch started.
    pub fn state<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let writes = self.writes.lock().unwrap();
        let v = match writes.iter().rev().find(|(k, _)| k == key) {
            Some((_, v)) => v.clone(),
            None => self.state.get(key)?.clone(),
        };
        drop(writes);
        if v.is_null() {
            return None;
        }
        serde_json::from_value(v).ok()
    }

    /// Every state key and its value, as [`state`](Self::state) reads them.
    pub fn state_map(&self) -> BTreeMap<String, Value> {
        let mut map = (*self.state).clone();
        for (k, v) in self.writes.lock().unwrap().iter() {
            map.insert(k.clone(), v.clone());
        }
        map.retain(|_, v| !v.is_null());
        map
    }

    /// Writes session state. The write is recorded with the tool batch; parallel writes to one
    /// key resolve in tool-call order.
    ///
    /// # Panics
    ///
    /// Panics if `value` fails to serialize to JSON.
    pub fn set_state(&self, key: impl Into<String>, value: impl Serialize) {
        let key = key.into();
        let v = serde_json::to_value(value).unwrap_or_else(|e| {
            panic!("session state value for `{key}` failed to serialize to JSON: {e}")
        });
        self.writes.lock().unwrap().push((key, v));
    }

    /// Removes a state key. Recorded like [`set_state`](Self::set_state).
    pub fn clear_state(&self, key: impl Into<String>) {
        self.writes.lock().unwrap().push((key.into(), Value::Null));
    }

    /// Records custom data in the session tree, after the batch's tool results. It is emitted
    /// as [`Event::Custom`](crate::Event::Custom) when the call ends, before its result. It never enters the context: for what a tool
    /// knows about its call that the model does not need, such as a diff for a transcript.
    ///
    /// # Panics
    ///
    /// Panics if `data` fails to serialize to JSON.
    pub fn custom(&self, kind: impl Into<String>, data: impl Serialize) {
        let kind = kind.into();
        let v = serde_json::to_value(data)
            .unwrap_or_else(|e| panic!("custom record `{kind}` failed to serialize to JSON: {e}"));
        self.custom.lock().unwrap().push((kind, v));
    }

    /// The state writes this call has made so far, in order, as the loop will record them with
    /// its batch: for a runner that keeps a call's effects to replay them.
    pub fn state_writes(&self) -> Vec<(String, Value)> {
        self.writes.lock().unwrap().clone()
    }

    /// The tools of the step the call came from, as the `Step` hooks left them (deferred ones
    /// included). Empty for a call run detached.
    pub fn tools(&self) -> &[Tool] {
        self.hooks.as_ref().map_or(&[], |h| h.tools())
    }

    /// The custom records this call has made so far, in order, as `(kind, data)`.
    pub fn custom_records(&self) -> Vec<(String, Value)> {
        self.custom.lock().unwrap().clone()
    }

    /// Emits an `action.log` event for this call.
    pub fn log(&self, text: impl Into<String>) {
        (self.log)(text.into())
    }
}
