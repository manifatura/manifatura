use serde::Serialize;
use serde_json::Value;

use crate::error::{Error, Panicked};
use crate::hook::InputKind;
use crate::runtime::SessionStatus;
use crate::tool::{ToolOutcome, ToolResult};
use crate::types::{Message, ModelCall, Usage};

/// How a turn ended without failing, in [`Event::TurnCompleted`].
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnStatus {
    /// The turn finished normally.
    Completed,
    /// A hook suspended the turn cleanly; continue later with
    /// [`Session::resume`](crate::Session::resume).
    Suspended {
        /// What suspended it, in the hook's own terms.
        kind: String,
        /// What goes with it, such as a wait token or pending call id.
        data: Value,
    },
}

/// Live session events, following eve's vocabulary. Deltas exist only in memory; messages are
/// also in the session records.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type")]
#[non_exhaustive]
pub enum Event {
    /// A turn began.
    #[serde(rename = "turn.started")]
    TurnStarted {
        /// The turn's id.
        turn: String,
    },
    /// A model call is about to be made.
    #[serde(rename = "step.started")]
    StepStarted {
        /// The turn's id.
        turn: String,
        /// The model call's number in the turn, from 1.
        step: usize,
        /// Input tokens for this step's request, as
        /// [`SessionStatus::context_tokens`](crate::SessionStatus::context_tokens) counts them.
        context_tokens: u64,
        /// The model's context window in tokens; `None` when it is not known.
        context_window: Option<u32>,
    },
    /// A compaction was written; `turn` is empty outside turns.
    #[serde(rename = "context.compacted")]
    Compacted {
        /// The turn's id, or empty.
        turn: String,
        /// The compaction's entry.
        entry: String,
        /// Estimated context tokens before the compaction.
        tokens_before: u64,
        /// Estimated context tokens after it.
        tokens_after: u64,
    },
    /// A message of the answer began, a progress update or the final answer when the provider says which; its
    /// text follows as [`Event::TextDelta`]s.
    #[serde(rename = "message.started")]
    MessageStarted {
        /// The turn's id.
        turn: String,
        /// What the message is for, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<crate::Phase>,
    },
    /// More of the answer's text, as it streams.
    #[serde(rename = "text.delta")]
    TextDelta {
        /// The turn's id.
        turn: String,
        /// The new text.
        text: String,
    },
    /// More of the model's reasoning, as it streams.
    #[serde(rename = "reasoning.delta")]
    ReasoningDelta {
        /// The turn's id.
        turn: String,
        /// The new text.
        text: String,
    },
    /// A message was recorded: the model's reply, or a batch of tool results.
    #[serde(rename = "message.appended")]
    MessageAppended {
        /// The turn's id.
        turn: String,
        /// The message's entry.
        entry: String,
        /// The message, as recorded.
        message: Message,
        /// The model call that wrote it, for a reply: its model, usage and timing; `None` for
        /// tool results.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call: Option<ModelCall>,
    },
    /// A tool call starts running.
    #[serde(rename = "action.started")]
    ActionStarted {
        /// The turn's id.
        turn: String,
        /// The call's id.
        call_id: String,
        /// The tool's name.
        name: String,
        /// The call's input, after `ToolCall` hooks.
        input: Value,
    },
    /// A line a running tool logged ([`ToolCx::log`](crate::ToolCx::log)). Sent to
    /// subscribers only, not to `Event` hooks.
    #[serde(rename = "action.log")]
    ActionLog {
        /// The turn's id.
        turn: String,
        /// The call's id.
        call_id: String,
        /// What the tool logged.
        text: String,
    },
    /// A tool call finished, or was denied.
    #[serde(rename = "action.result")]
    ActionResult {
        /// The turn's id.
        turn: String,
        /// The call's id.
        call_id: String,
        /// The tool's name.
        name: String,
        /// What the tool did, before the `ToolResult` hooks: its result, or why there is none.
        outcome: ToolOutcome,
        /// What the model got, after them.
        sent: ToolResult,
        /// Milliseconds the call ran, from [`Event::ActionStarted`] (after any approval) to its
        /// result, less the time the hooks it ran took to answer
        /// ([`ToolCx::run`](crate::ToolCx::run)); `0` for a call denied before it ran.
        #[serde(default)]
        duration_ms: u64,
    },
    /// Custom data a hook ([`HookCx::custom`](crate::HookCx::custom)) or a tool
    /// ([`ToolCx::custom`](crate::ToolCx::custom)) recorded. It is in the session records too,
    /// and never in the context. A hook's comes once it is saved; a tool's as its call ends,
    /// before [`Event::ActionResult`], and is saved with the batch. `turn` is empty outside
    /// turns.
    #[serde(rename = "custom")]
    Custom {
        /// The turn's id, or empty.
        turn: String,
        /// The custom record's entry. A tool's is sent before its batch is stored, under the
        /// id it is stored with.
        entry: String,
        /// The call that wrote it, for a tool's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        /// What the data is, chosen by whoever wrote it.
        kind: String,
        /// The data.
        data: Value,
    },
    /// A prompt or steer is waiting for its turn's next safe point (a prompt, for its turn to
    /// start). Sent to subscribers only, not to `Event` hooks.
    #[serde(rename = "input.queued")]
    InputQueued {
        /// The turn it is for: a prompt's own, or the turn a steer is for.
        turn: String,
        /// The input's id: a prompt's turn id, or a steer's
        /// [`Steered::input`](crate::Steered::input).
        id: String,
        /// Where it comes from.
        kind: InputKind,
        /// Its text, before `Input` hooks.
        text: String,
    },
    /// A user message was recorded, after its `Input` hooks: a queued input, or a
    /// continuation, which is placed without being queued.
    #[serde(rename = "input.placed")]
    InputPlaced {
        /// The turn's id.
        turn: String,
        /// The input's id, as `input.queued` gave it; a continuation's own.
        id: String,
        /// Where it comes from.
        kind: InputKind,
        /// The message's entry.
        entry: String,
    },
    /// A queued input was not recorded: an `Input` hook dropped it, or its turn ended or never
    /// ran first.
    #[serde(rename = "input.dropped")]
    InputDropped {
        /// The turn it was for.
        turn: String,
        /// The input's id.
        id: String,
    },
    /// A model call failed, and what it streamed won't be recorded. Sent before the
    /// `ModelError` hooks run, so before any retry.
    #[serde(rename = "message.dropped")]
    MessageDropped {
        /// The turn's id.
        turn: String,
    },
    /// The session's model, effort or label changed.
    #[serde(rename = "status.changed")]
    StatusChanged {
        /// The session's status now.
        status: SessionStatus,
    },
    /// The session moved to another branch ([`Session::branch`](crate::Session::branch)).
    #[serde(rename = "branch.changed")]
    BranchChanged {
        /// The entry the next message follows; `None` for an empty branch.
        leaf: Option<String>,
    },
    /// The session takes no more jobs: something panicked outside a turn. Sent to subscribers
    /// only, not to `Event` hooks.
    #[serde(rename = "session.closed")]
    SessionClosed {
        /// What panicked.
        reason: Panicked,
    },
    /// A turn ended: the last event of every turn.
    #[serde(rename = "turn.completed")]
    TurnCompleted {
        /// The turn's id.
        turn: String,
        /// How it ended: `Ok(TurnStatus::Completed)` when the model finished,
        /// `Ok(TurnStatus::Suspended { .. })` when a hook suspended it, or why it failed;
        /// `Err(Error::Aborted)` when it was aborted.
        result: Result<TurnStatus, Error>,
        /// The tokens every model call of the turn used, added up.
        usage: Usage,
    },
}

impl Event {
    /// The entry the event says was recorded, if it names one: a message, custom record,
    /// placed input or compaction.
    pub fn entry(&self) -> Option<&str> {
        match self {
            Event::MessageAppended { entry, .. }
            | Event::Custom { entry, .. }
            | Event::InputPlaced { entry, .. }
            | Event::Compacted { entry, .. } => Some(entry),
            _ => None,
        }
    }

    /// The id of the turn the event belongs to; empty for a compaction or custom record outside
    /// turns, and for a change to the session itself (status, branch, closing).
    pub fn turn(&self) -> &str {
        match self {
            Event::StatusChanged { .. }
            | Event::BranchChanged { .. }
            | Event::SessionClosed { .. } => "",
            Event::TurnStarted { turn }
            | Event::StepStarted { turn, .. }
            | Event::Compacted { turn, .. }
            | Event::MessageStarted { turn, .. }
            | Event::TextDelta { turn, .. }
            | Event::ReasoningDelta { turn, .. }
            | Event::MessageAppended { turn, .. }
            | Event::ActionStarted { turn, .. }
            | Event::ActionLog { turn, .. }
            | Event::ActionResult { turn, .. }
            | Event::Custom { turn, .. }
            | Event::InputQueued { turn, .. }
            | Event::InputPlaced { turn, .. }
            | Event::InputDropped { turn, .. }
            | Event::MessageDropped { turn }
            | Event::TurnCompleted { turn, .. } => turn,
        }
    }
}
