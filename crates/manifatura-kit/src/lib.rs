//! Hook bundles for the Manifatura loop. Nothing here runs unless an app adds it; everything is
//! built only on the public API of `manifatura-core`.
//!
//! | Item | What it is |
//! | --- | --- |
//! | [`Summarizer`] | A [`Compactor`](manifatura_core::Compactor) that asks a model for a summary |
//! | [`compaction::drop_old_results`] | A `Context` hook: leaves the results of older turns out of what is sent |
//! | [`compaction::trim_results`] | A `Context` hook: stubs old, long tool results in what is sent |
//! | [`compaction::on_overflow`] | A `ModelError` hook: compacts once and retries |
//! | [`compaction::auto`] | A `StepEnd` hook: compacts past a share of the window |
//! | [`context`] | `AGENTS.md` files from the repository root down, a system prompt around them, and [`ContextFiles::nested`](context::ContextFiles::nested): those in directories reached later, as notes |
//! | [`approve`], [`approve_when`], [`approve_by`] | A `ToolCall` hook that asks someone first |
//! | [`Approvals`] | Pending approval requests with ids, answerable from any client |
//! | [`catalog`] | Deferred tools behind `find_tools` and `run_tool` |
//! | [`repair`] | Coerces tool inputs to the schema |
//! | [`retry`], [`Retry`] | A `ModelError` hook: retries rate limits, server and network failures, with backoff |
//! | [`tool_failures`] | A `ToolResult` hook: words each failed call for the model |
//! | [`max_steps`], [`MaxSteps`] | Ends a turn that makes more than `n` model calls since the last prompt or steer |
//! | [`system_delta`] | Keeps the first system prompt; later changes become notes |
//! | [`Titler`] | Asks a model for a session's title from its first request, kept as its label |
//! | [`generate`] | Single-shot non-loop calls: [`generate_text`], [`generate_json`], and typed [`generate_object`] |
//! | [`task`] | The `task` tool: hands a self-contained task to a subagent in a child session |
//! | [`agents`] | Agents written as Markdown files, and building an agent from another |
//! | [`tokens::Chars`] | A token [`Estimator`](manifatura_core::Estimator) that counts characters |
//!
//! Order matters where bundles look at the same calls: add [`catalog`] before bundles that look
//! at tool names, such as [`approve`], so they see the real tool rather than `run_tool`; add
//! [`system_delta`] last, after every hook that changes the instructions or tools.
//!
//! ```
//! use manifatura_core::Agent;
//! use manifatura_kit as kit;
//!
//! let agent = Agent::new("You help.")
//!     .hooks(kit::catalog())
//!     .hooks(kit::approve(["exec_command"], |_call| async { kit::Answer::Allow }))
//!     .hooks(kit::system_delta());
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod agents;
mod approve;
mod catalog;
pub mod compaction;
pub mod context;
mod failures;
pub mod generate;
mod repair;
mod retry;
mod steps;
mod system_delta;
pub mod task;
pub mod title;
pub mod tokens;
mod tools;

pub use approve::{
    Action, Answer, ApprovalEvent, Approvals, Request, approval_key, approve, approve_by,
    approve_when, call_scope, record,
};
pub use catalog::{CALL_TOOL, SEARCH_TOOL, catalog, catalog_with, unwrap_call};
pub use compaction::Summarizer;
pub use failures::tool_failures;
pub use generate::{GenerateError, Generated, generate_json, generate_object, generate_text};
pub use repair::{repair, repair_input};
pub use retry::{Retry, retry};
pub use steps::{MaxSteps, max_steps};
pub use system_delta::system_delta;
pub use title::{Title, Titler};
pub use tools::{name_matches, tool_alias, tool_matches};
