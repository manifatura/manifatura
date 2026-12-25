//! What a manifatura agent does, who may allow it, and what it did.
//!
//! | Item | What it is |
//! | --- | --- |
//! | [`Actions`] | The tool runner: replays a call from its journal, asks about it, marks it started, runs it, records it, always in that order |
//! | [`Authorize`], [`Authorization`] | The hook event asking whether an [`Action`] may happen: a rule allows, denies or asks, and any denial wins |
//! | [`authorize`] | Asks it from inside a tool, about what the tool finds while it runs |
//! | [`ask`], [`ask_when`], [`ask_by`] | Rules that say which actions need approval |
//! | [`Question`], [`Approver`] | What a rule asks, and who answers it |
//! | [`Approvals`] | The approver for a person at a prompt: pending requests with ids, answerable from any client |
//! | [`Journal`], [`MemoryJournal`] | The record of calls `Actions` consults, and one that lasts as long as the process |
//! | [`required`] | The hooks every bundle that relies on `Actions` brings |
//! | [`tool_alias`], [`tool_matches`], [`name_matches`] | Naming tools in rules |
//!
//! `Actions` is the runtime's runner, and brings the hooks it needs. Rules go to
//! [`Actions::authorize`], or on an agent as any hooks do. Transforms of calls (`ToolCall` hooks) have all run before
//! `Actions` sees a call, so what it asks about is the call as it runs.
//!
//! ```
//! use manifatura_actions::{self as actions, Actions, Answer};
//! use manifatura_core::{Agent, Runtime};
//!
//! let runtime = Runtime::builder()
//!     .runner(
//!         Actions::new()
//!             .authorize(actions::ask(["exec_command"]))
//!             .on_approval(|_request| async { Answer::Allow }),
//!     )
//!     .build();
//! # let _ = runtime;
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod action;
mod actions;
mod approvals;
mod asking;
mod authorize;
mod journal;
mod names;

pub use action::Action;
pub use actions::{Actions, required};
pub use approvals::{
    Answer, ApprovalEvent, Approvals, Request, approval_key, ask, ask_by, ask_when, call_scope,
};
pub use asking::{Approver, Asked, Question};
pub use authorize::{Authorization, Authorize, authorize};
pub use journal::{CallKey, Found, Journal, JournalError, MemoryJournal, Recorded, Restart};
pub use names::{name_matches, tool_alias, tool_matches};
