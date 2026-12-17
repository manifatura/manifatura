//! Hook events: one type per point in the loop.
//!
//! Register a hook with [`Hooks::on`](crate::Hooks::on) (or [`Agent::on`](crate::Agent::on),
//! [`RuntimeBuilder::on`](crate::RuntimeBuilder::on)); the event type in the closure's signature
//! picks the point:
//!
//! ```
//! use manifatura_core::{Agent, hook};
//!
//! let agent = Agent::new("…").on(|e: hook::ToolCall, _cx| async move {
//!     if e.call.name == "exec_command" {
//!         return hook::ToolDecision::Deny("no shell here".into());
//!     }
//!     hook::ToolDecision::Run(e)
//! });
//! ```
//!
//! Events are passed by value and each hook returns what to use next:
//!
//! | Event | Returns | With several hooks |
//! | --- | --- | --- |
//! | [`SessionStart`] | `()` | all run |
//! | [`Input`] | `Option<Input>`; `None` drops the input | chained; `None` stops |
//! | [`TurnStart`] | `()` | all run |
//! | [`UnfinishedCalls`] | [`UnfinishedDecision`] | the first `Continue` wins; default `Interrupt` |
//! | [`Step`] | `Step`: the instructions and tools for this model call | chained |
//! | [`Context`] | `Context`: the messages sent this step (not persisted) | chained |
//! | [`Request`] | `Request`: the final model request | chained |
//! | [`ModelError`] | [`Recover`] | the first `Retry` wins |
//! | [`Response`] | `Response`: the assistant message, persisted afterwards | chained |
//! | [`StepEnd`] | `()` | all run |
//! | [`ToolCall`] | [`ToolDecision`] | chained; `Deny`, `Result` and `Suspend` stop |
//! | [`ToolResult`] | `ToolResult`, persisted with the batch | chained |
//! | [`TurnEnd`] | [`Next`] | the first `Continue` wins |
//! | [`BeforeCompact`] | [`CompactDecision`] | chained; `Summary` and `Cancel` stop |
//! | [`Compacted`] | `()` | all run |
//! | [`Event`] | `()` | all run, inline: keep them quick, or use `Session::subscribe` |
//! | [`Authorize<T>`] | [`Authorization`] | all must allow; the first `Deny` stops |
//!
//! The loop runs the hooks for every event above but [`Authorize`]. A tool asks those itself,
//! before it does something only it knows about, with
//! [`ToolCx::authorize`](crate::ToolCx::authorize) ([`HookCx::authorize`](crate::HookCx::authorize)
//! in a hook). An app can define hook events of its own by implementing [`HookEvent`], and run
//! their hooks with [`ToolCx::run`](crate::ToolCx::run) or [`HookCx::run`](crate::HookCx::run).
//! Their hooks are registered with [`Hooks::on`](crate::Hooks::on) like any other, and
//! subagents inherit them.
//!
//! ```
//! use manifatura_core::{Agent, ToolCx, hook::{Authorization, Authorize}};
//!
//! /// Asked before a tool connects to a host.
//! #[derive(Clone, Debug)]
//! struct Connect { host: String }
//!
//! let agent = Agent::new("…").on(|a: Authorize<Connect>, _cx| async move {
//!     match a.0.host.ends_with(".internal") {
//!         true => Authorization::Deny(format!("{} is internal", a.0.host)),
//!         false => Authorization::Allow,
//!     }
//! });
//!
//! async fn fetch(cx: &ToolCx, host: &str) -> Result<(), String> {
//!     if let Authorization::Deny(why) = cx.authorize(Connect { host: host.into() }).await {
//!         return Err(why);
//!     }
//!     Ok(())
//! }
//! ```

use serde::Serialize;
use std::ops::ControlFlow;

use crate::compact::CompactPlan;
use crate::event::Event;
use crate::tool::Tool;
use crate::types::{Message, ModelRequest, ProviderError, StopReason, Usage};

/// An event hooks run on: one of the loop's (the types in this module) or one an app defines.
///
/// Hooks for an event run in the order registered. Each gets the event and returns an `Out`;
/// [`next`](Self::next) says whether that answer is final or what the next hook gets, and
/// [`finish`](Self::finish) gives the answer when every hook has passed, or none is
/// registered. The usual shapes:
///
/// - Chained: each hook returns the event, changed or not, for the next: `Out = Self`,
///   `next` continues with it, `finish` returns it.
/// - Observed: every hook sees the same event: `Out = ()`, [`keep`](Self::keep) returns a
///   copy, `next` continues with it.
/// - Decided: a hook may stop the chain with an answer, as [`Authorize`] does.
pub trait HookEvent: Sized + Send + 'static {
    /// What a hook returns.
    type Out: Send + 'static;

    /// A copy of the event for the next hook, for events where a hook's answer does not
    /// carry one (every hook sees the same event, or an answer may let the next hook go on).
    fn keep(&self) -> Option<Self> {
        None
    }

    /// Given one hook's answer and the copy [`keep`](Self::keep) made, either the event for
    /// the next hook or the final answer.
    fn next(out: Self::Out, kept: Option<Self>) -> ControlFlow<Self::Out, Self>;

    /// The answer when every hook has passed (or none is registered).
    fn finish(self) -> Self::Out;
}

macro_rules! transform {
    ($($t:ty),*) => {$(
        impl HookEvent for $t {
            type Out = $t;
            fn next(out: $t, _: Option<$t>) -> ControlFlow<$t, $t> {
                ControlFlow::Continue(out)
            }
            fn finish(self) -> $t {
                self
            }
        }
    )*};
}

macro_rules! observe {
    ($($t:ty),*) => {$(
        impl HookEvent for $t {
            type Out = ();
            fn keep(&self) -> Option<$t> {
                Some(self.clone())
            }
            fn next(_: (), kept: Option<$t>) -> ControlFlow<(), $t> {
                match kept {
                    Some(e) => ControlFlow::Continue(e),
                    None => ControlFlow::Break(()),
                }
            }
            fn finish(self) {}
        }
    )*};
}

/// The session was opened in this process: `resumed` when it already had entries.
#[derive(Clone, Debug)]
pub struct SessionStart {
    /// Whether the session already had entries in its store.
    pub resumed: bool,
}

/// A user message before it is recorded and sent: a prompt, a steer, or a `TurnEnd` hook's
/// [`Next::Continue`]. Change `text`, or return `None` to drop it. A dropped prompt ends the
/// turn without a model call; a dropped steer is left out and the turn goes on; a dropped
/// continuation ends the turn, unless a steer is waiting.
///
/// What the hooks record (state, custom records, notes) lands just before the message.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Input {
    /// The message's text.
    pub text: String,
    /// Where it comes from. A hook that changes `text` keeps it.
    pub kind: InputKind,
}

impl Input {
    /// A message of `kind` with `text`.
    pub fn new(text: impl Into<String>, kind: InputKind) -> Self {
        Self {
            text: text.into(),
            kind,
        }
    }
}

/// Where a user message comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum InputKind {
    /// [`Session::prompt`](crate::Session::prompt): starts a turn.
    Prompt,
    /// [`Session::steer`](crate::Session::steer) or
    /// [`Session::steer_turn`](crate::Session::steer_turn): from outside the turn.
    Steer,
    /// [`HookCx::steer`](crate::HookCx::steer): from a hook.
    HookSteer,
    /// A `TurnEnd` hook's [`Next::Continue`].
    Continuation,
}

impl HookEvent for Input {
    type Out = Option<Input>;
    fn next(out: Option<Input>, _: Option<Input>) -> ControlFlow<Option<Input>, Input> {
        match out {
            Some(i) => ControlFlow::Continue(i),
            None => ControlFlow::Break(None),
        }
    }
    fn finish(self) -> Option<Input> {
        Some(self)
    }
}

/// A turn starts, after its user message was recorded.
#[derive(Clone, Debug)]
pub struct TurnStart;

/// Unanswered tool calls found at the start of a turn (from a suspended or interrupted turn).
///
/// With no hook registered (or when every hook returns [`UnfinishedDecision::Interrupt`]), core
/// marks each call as [`ToolFailure::Interrupted`](crate::ToolFailure::Interrupted) and passes it
/// through the `ToolResult` hooks. A hook that returns [`UnfinishedDecision::Continue`] runs them
/// through the normal `ToolCall` / execution / `ToolResult` pipeline instead.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct UnfinishedCalls {
    /// The tool calls without a recorded result yet.
    pub calls: Vec<crate::types::ToolCall>,
    /// The tools available to resolve them (starts as the agent's own).
    pub tools: Vec<Tool>,
}

/// What happens to unanswered tool calls at turn start.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum UnfinishedDecision {
    /// Mark every unanswered call as [`ToolFailure::Interrupted`](crate::ToolFailure::Interrupted)
    /// (default).
    Interrupt,
    /// Run the unanswered calls through the normal `ToolCall` / execution / `ToolResult` pipeline
    /// with these tools.
    Continue(Vec<Tool>),
}

impl HookEvent for UnfinishedCalls {
    type Out = UnfinishedDecision;
    fn keep(&self) -> Option<Self> {
        Some(self.clone())
    }
    fn next(out: UnfinishedDecision, kept: Option<Self>) -> ControlFlow<UnfinishedDecision, Self> {
        match (out, kept) {
            (UnfinishedDecision::Interrupt, Some(e)) => ControlFlow::Continue(e),
            (out, _) => ControlFlow::Break(out),
        }
    }
    fn finish(self) -> UnfinishedDecision {
        UnfinishedDecision::Interrupt
    }
}

/// Before each model call: the instructions (system prompt) and tools to offer. Starts as the
/// agent's own; a hook may change both, e.g. to add a tool once some state is set.
#[derive(Clone, Debug)]
pub struct Step {
    /// The system prompt for this call.
    pub instructions: String,
    /// The tools for this call. Deferred ones are not offered to the model, but run when a
    /// call names them.
    pub tools: Vec<Tool>,
}

impl Step {
    /// The step with `tool` offered too.
    pub fn tool(mut self, tool: impl AsRef<Tool>) -> Self {
        self.tools.push(tool.as_ref().clone());
        self
    }

    /// The step without the tool called `name`.
    pub fn without_tool(mut self, name: &str) -> Self {
        self.tools.retain(|t| t.name() != name);
        self
    }

    /// Whether a tool called `name` is offered in this step.
    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.name() == name)
    }
}

/// The messages sent with this step's request. Changes apply to this request only; the
/// session keeps the originals.
#[derive(Clone, Debug)]
pub struct Context {
    /// The messages, oldest first.
    pub messages: Vec<Message>,
}

/// The request as it will be sent.
#[derive(Clone, Debug)]
pub struct Request {
    /// The request the provider gets.
    pub request: ModelRequest,
}

/// The model call failed. `attempt` counts failures in this turn, from 1.
#[derive(Clone, Debug)]
pub struct ModelError {
    /// What the provider reported.
    pub error: ProviderError,
    /// Failures so far in this turn, counting this one.
    pub attempt: usize,
}

/// What to do after a failed model call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Recover {
    /// Fail the turn with the error.
    Fail,
    /// Run the step again, after any compaction a hook asked for
    /// ([`HookCx::compact`](crate::HookCx::compact)). The retry is a model call like any
    /// other: it goes through the [`Step`] hooks again, so a hook that bounds steps bounds
    /// retries too.
    Retry,
}

impl HookEvent for ModelError {
    type Out = Recover;
    fn keep(&self) -> Option<Self> {
        Some(self.clone())
    }
    fn next(out: Recover, kept: Option<Self>) -> ControlFlow<Recover, Self> {
        match (out, kept) {
            (Recover::Fail, Some(e)) => ControlFlow::Continue(e),
            (out, _) => ControlFlow::Break(out),
        }
    }
    fn finish(self) -> Recover {
        Recover::Fail
    }
}

/// The model's response, before it is recorded.
#[derive(Clone, Debug)]
pub struct Response {
    /// The assistant message: text, reasoning and tool calls.
    pub message: Message,
    /// Tokens the call used, as the provider reported them.
    pub usage: Usage,
    /// Why the model stopped.
    pub stop: StopReason,
}

/// A step finished: its usage, and the estimated size of the context against the window.
#[derive(Clone, Debug)]
pub struct StepEnd {
    /// Tokens the call used, as the provider reported them.
    pub usage: Usage,
    /// Input tokens of the context now, including the response, as
    /// [`SessionStatus::context_tokens`](crate::SessionStatus::context_tokens) counts them.
    pub context_tokens: u64,
    /// The model's context window, when known.
    pub context_window: Option<u32>,
}

/// A tool call the model made, before it runs. `tool` is the tool it names, when there is
/// one. A hook that changes `call.name` sets `tool` to match, as later hooks read it.
#[derive(Clone, Debug)]
pub struct ToolCall {
    /// The call: its id, the tool's name and the input.
    pub call: crate::types::ToolCall,
    /// The tool `call.name` names in this step; `None` for an unknown name.
    pub tool: Option<Tool>,
}

/// What happens to a tool call.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ToolDecision {
    /// Run it (possibly changed: another tool, other input; the call id is kept).
    Run(ToolCall),
    /// Do not run it. The `ToolResult` hooks get `Err(ToolFailure::Denied { reason })`, and
    /// decide what the model reads.
    Deny(String),
    /// Do not run it; use this result instead.
    Result(crate::tool::ToolResult),
    /// Pause the turn cleanly without running this call (or later calls in the batch) and without
    /// committing a partial tool-result message. Any earlier concurrent calls already planned to
    /// run finish first so their `ToolResult` hooks run. Continue later with
    /// [`Session::resume`](crate::Session::resume).
    Suspend {
        /// What suspended the turn, in the hook's own terms.
        kind: String,
        /// What goes with it, such as a wait token or call id.
        data: serde_json::Value,
    },
}

impl HookEvent for ToolCall {
    type Out = ToolDecision;
    fn next(out: ToolDecision, _: Option<Self>) -> ControlFlow<ToolDecision, Self> {
        match out {
            ToolDecision::Run(e) => ControlFlow::Continue(e),
            d => ControlFlow::Break(d),
        }
    }
    fn finish(self) -> ToolDecision {
        ToolDecision::Run(self)
    }
}

/// A tool call's result, before it is recorded: the tool's own, or why there is none (a
/// denied, unknown or interrupted call, invalid input, a panic). Here the agent decides what the
/// model reads for a failure, by answering it with `Ok`. A failure still here after every hook
/// reaches the model as an error result with no text.
///
/// ```
/// use manifatura_core::{Agent, ToolFailure, ToolResult, hook};
///
/// let agent = Agent::new("…").on(|mut e: hook::ToolResult, _cx| async move {
///     if let Err(failure) = &e.result {
///         let text = match failure {
///             ToolFailure::Denied { reason } => format!("The user said no: {reason}"),
///             ToolFailure::Interrupted => "Interrupted; check its effects.".into(),
///             other => other.to_string(),
///         };
///         e.result = Ok(ToolResult::error(text));
///     }
///     e
/// });
/// ```
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ToolResult {
    /// The call the result answers.
    pub call: crate::types::ToolCall,
    /// The tool's result, or why there is none.
    pub result: crate::tool::ToolOutcome,
    /// Session state writes the tool recorded through
    /// [`ToolCx::set_state`](crate::ToolCx::set_state) /
    /// [`ToolCx::clear_state`](crate::ToolCx::clear_state). Empty when the tool did not run.
    pub state_writes: Vec<(String, serde_json::Value)>,
    /// Custom records the tool recorded through [`ToolCx::custom`](crate::ToolCx::custom). Empty
    /// when the tool did not run.
    pub custom: Vec<(String, serde_json::Value)>,
}

impl ToolResult {
    /// A `ToolResult` hook event with no tool-recorded writes or custom records.
    pub fn new(call: crate::types::ToolCall, result: crate::tool::ToolOutcome) -> Self {
        Self {
            call,
            result,
            state_writes: Vec::new(),
            custom: Vec::new(),
        }
    }
}

/// The model finished the turn (it stopped without tool calls, or a tool ended the turn).
/// Not run when a turn fails or is aborted.
#[derive(Clone, Debug)]
pub struct TurnEnd {
    /// The model's last message.
    pub message: Message,
    /// Tokens used over the whole turn.
    pub usage: Usage,
}

/// What happens when the model finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Next {
    /// End the turn.
    Done,
    /// Keep the turn going, with this as a user message: "you're not done". It passes through
    /// the [`Input`] hooks as [`InputKind::Continuation`]. Nothing in core bounds how often a
    /// hook continues; a step limit such as `kit::max_steps` does.
    Continue(String),
}

impl HookEvent for TurnEnd {
    type Out = Next;
    fn keep(&self) -> Option<Self> {
        Some(self.clone())
    }
    fn next(out: Next, kept: Option<Self>) -> ControlFlow<Next, Self> {
        match (out, kept) {
            (Next::Done, Some(e)) => ControlFlow::Continue(e),
            (out, _) => ControlFlow::Break(out),
        }
    }
    fn finish(self) -> Next {
        Next::Done
    }
}

/// A compaction is about to summarise `plan.messages`.
#[derive(Clone, Debug)]
pub struct BeforeCompact {
    /// What would be summarised; a hook may change the plan.
    pub plan: CompactPlan,
}

/// What happens to a compaction.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum CompactDecision {
    /// Summarise (possibly a changed plan, e.g. another focus).
    Proceed(BeforeCompact),
    /// Use this summary; the compactor is not called.
    Summary(String),
    /// Do not compact.
    Cancel,
}

impl HookEvent for BeforeCompact {
    type Out = CompactDecision;
    fn next(out: CompactDecision, _: Option<Self>) -> ControlFlow<CompactDecision, Self> {
        match out {
            CompactDecision::Proceed(e) => ControlFlow::Continue(e),
            d => ControlFlow::Break(d),
        }
    }
    fn finish(self) -> CompactDecision {
        CompactDecision::Proceed(self)
    }
}

/// A compaction was written.
#[derive(Clone, Debug)]
pub struct Compacted {
    /// The summary that now stands in for the earlier context.
    pub summary: String,
    /// The entry the kept context starts at.
    pub first_kept: String,
    /// Estimated input tokens before compacting.
    pub tokens_before: u64,
    /// Estimated input tokens after.
    pub tokens_after: u64,
}

/// May this happen? Asked by the code about to do it, a tool or a hook, with what it is about
/// to do as `T` ([`HookCx::authorize`](crate::HookCx::authorize),
/// [`ToolCx::authorize`](crate::ToolCx::authorize)); each `T` gets its own hooks, so hooks for
/// `Authorize<Connect>` never see `Authorize<Delete>`. Every hook must allow it: the
/// first to deny decides, and with no hook it is allowed. A policy answers these as it answers
/// tool calls.
#[derive(Clone, Debug)]
pub struct Authorize<T>(pub T);

/// The answer to an [`Authorize`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Authorization {
    /// It may happen; the next hook is asked too.
    Allow,
    /// It may not: why, for the model or the person.
    Deny(String),
}

impl<T: Clone + Send + 'static> HookEvent for Authorize<T> {
    type Out = Authorization;
    fn keep(&self) -> Option<Self> {
        Some(self.clone())
    }
    fn next(out: Authorization, kept: Option<Self>) -> ControlFlow<Authorization, Self> {
        match (out, kept) {
            (Authorization::Allow, Some(e)) => ControlFlow::Continue(e),
            (out, _) => ControlFlow::Break(out),
        }
    }
    fn finish(self) -> Authorization {
        Authorization::Allow
    }
}

transform!(Step, Context, Request, Response, ToolResult);
observe!(SessionStart, TurnStart, StepEnd, Compacted, Event);
