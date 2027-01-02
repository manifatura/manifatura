//! Foundation: the agent loop, typed hooks, sessions, the context, and the cross-crate traits.
//!
//! The loop decides nothing a hook could decide. Policy (approvals, compaction, input repair)
//! is registered as hooks by whoever builds on top.
//!
//! ```no_run
//! # async fn demo(provider: impl manifatura_core::Provider + 'static) -> Result<(), manifatura_core::Error> {
//! use manifatura_core::{Agent, Runtime, SessionId, hook};
//!
//! let agent = Agent::new("You are concise.").on(|e: hook::ToolCall, _cx| async move {
//!     println!("calling {}", e.call.name);
//!     e
//! });
//! let rt = Runtime::builder().provider(provider).build();
//! let reply = rt.session(&agent, SessionId::new()).prompt("Hi").await?.wait().await?;
//! println!("{reply}");
//! # Ok(()) }
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod agent;
mod compact;
mod context;
mod env;
mod error;
mod event;
pub mod hook;
mod hooks;
mod model;
mod provider;
mod record;
mod runner;
mod runtime;
mod tool;
mod turn;
mod types;
mod watch;

pub use agent::{Agent, Estimator};
pub use compact::{CompactCx, CompactPlan, CompactReport, Compactor};
pub use context::SessionSnapshot;
pub use env::{
    DirEntry, Env, ExecSpec, FileKind, Process, ProcessInput, SpawnSpec, Spawned, Stat, TtySize,
};
pub use error::{CompactionError, Error, Panicked, Stopped};
pub use event::{Event, TurnStatus};
pub use hook::HookEvent;
pub use hooks::{HookCx, Hooks};
pub use model::{ModelInfo, ModelRef, ModelRefError, Reasoning};
pub use provider::{Abort, Provider};
pub use record::{
    Entry, Lineage, MemoryStore, Origin, RECORD_VERSION, Record, SessionId, SessionMeta, Store,
    StoreError, lineage, new_id, session_meta,
};
pub use runner::{AnyRunner, ToolRunner};
pub use runtime::{
    Reply, Runtime, RuntimeBuilder, Session, SessionStatus, Steered, Suspended, Turn, TurnOutcome,
};
pub use tool::{
    IntoToolResult, Json, Tool, ToolBuilder, ToolCx, ToolError, ToolFailure, ToolHandler,
    ToolOutcome, ToolResult, schema_for,
};
pub use types::{
    Content, Effort, EffortChoice, ErrorKind, Grammar, GrammarSyntax, Media, MediaSource, Message,
    ModelCall, ModelRequest, Native, OutputFormat, Phase, ProviderError, Response, Role,
    StopReason, StreamEvent, TEXT_INPUT, Timing, ToolCall, ToolChoice, ToolFormat, ToolSpec, Usage,
    system_note_text, text_input_schema,
};
pub use watch::{CallInFlight, CallResult, CustomInFlight, InFlight, QueuedInput, TurnInFlight};

pub use async_trait::async_trait;
pub use futures_util::stream::BoxStream;
