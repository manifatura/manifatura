//! Durable execution for [`manifatura_core`]: crash-resumable turns, write-ahead tool journaling,
//! idempotency policies, and process-surviving approvals.
//!
//! Everything in this crate builds strictly on `manifatura-core`'s public API (`Hooks`,
//! [`Session::resume`](manifatura_core::Session::resume),
//! [`hook::UnfinishedCalls`](manifatura_core::hook::UnfinishedCalls), and
//! [`ToolDecision::Suspend`](manifatura_core::hook::ToolDecision::Suspend)). Conversation history
//! stays in [`Store`](manifatura_core::Store), while ephemeral in-flight checkpoints and pending
//! wait indexes live in a [`Journal`].
//!
//! ```no_run
//! # async fn demo(rt: manifatura_core::Runtime) -> Result<(), manifatura_core::Error> {
//! use std::sync::Arc;
//! use manifatura_core::{Agent, SessionId};
//! use manifatura_durable::{Durable, DurableApprovals, MemoryJournal};
//!
//! let journal = Arc::new(MemoryJournal::new());
//! let approvals = DurableApprovals::new(journal.clone());
//! let durable = Durable::new(journal)
//!     .idempotent_tools(["read", "grep", "glob"])
//!     .gate(approvals.gate_by(|call| call.name == "exec_command", "approval"));
//!
//! let agent = Agent::new("Be helpful.").hooks(durable.hooks());
//! let session = rt.session(&agent, SessionId::from("job-1"));
//! let outcome = session.prompt("Inspect the repo").await?.wait().await?;
//! # let _ = outcome;
//! # Ok(()) }
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod approve;
mod durable;
mod journal;

#[cfg(feature = "testing")]
#[cfg_attr(docsrs, doc(cfg(feature = "testing")))]
pub mod testing;

pub use approve::DurableApprovals;
pub use durable::{CrashRecovery, Durable, Gate, GateDecision};
pub use journal::{
    BatchKey, CallRecord, FileJournal, Journal, JournalError, MemoryJournal, PendingWait,
    WaitDecision,
};
