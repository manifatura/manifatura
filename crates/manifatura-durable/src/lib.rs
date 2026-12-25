//! Durable execution for manifatura: turns that survive a crash, calls that never run twice
//! unasked, and approvals that outlive the process.
//!
//! [`Durable`] is a journal for `manifatura-actions`' [`Actions`](manifatura_actions::Actions)
//! runner, keeping each call in [`Storage`]: the conversation stays in the session's
//! [`Store`](manifatura_core::Store), the calls in flight and the waits on them here. Its
//! [`hooks`](Durable::hooks) send unanswered calls back through `Actions` after a restart, and
//! its [`gates`](Durable::gates) keep waits answered from any process.
//!
//! ```no_run
//! # async fn demo(provider: impl manifatura_core::Provider + 'static) -> Result<(), manifatura_core::Error> {
//! use std::sync::Arc;
//! use manifatura_actions::Actions;
//! use manifatura_core::{Agent, Runtime, SessionId};
//! use manifatura_durable::{Resume, Durable, DurableApprovals, FileStorage, Storage};
//!
//! let storage: Arc<dyn Storage> = Arc::new(FileStorage::open(".durable").unwrap());
//! let approvals = DurableApprovals::new(storage.clone());
//! let durable = Durable::new(storage, None, |r| async move {
//!     match r.call.name.as_str() {
//!         // Safe to run again after a crash; anything else waits for a person.
//!         "read" | "grep" | "glob" => Resume::RunAgain,
//!         _ => Resume::Suspend {
//!             kind: "interrupted".into(),
//!             data: serde_json::json!({ "tool": r.call.name, "input": r.call.input }),
//!         },
//!     }
//! });
//!
//! let rt = Runtime::builder()
//!     .provider(provider)
//!     .runner(Actions::new().journal(durable.clone()))
//!     .hooks(durable.hooks())
//!     .hooks(durable.gates([approvals.gate_by(|a| a.name == "exec_command", "approval")]))
//!     .build();
//! let session = rt.session(&Agent::new("Be helpful."), SessionId::from("job-1"));
//! let outcome = session.prompt("Inspect the repo").await?.wait().await?;
//! # let _ = outcome;
//! # Ok(()) }
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod approve;
mod durable;
mod storage;

#[cfg(feature = "testing")]
#[cfg_attr(docsrs, doc(cfg(feature = "testing")))]
pub mod testing;

pub use approve::DurableApprovals;
pub use durable::{Durable, DurableActions, Gate, GateDecision, Recovery, Resume, Resuming};
pub use storage::{
    BatchKey, CallEntry, CallRecord, FileStorage, MemoryStorage, PendingWait, Storage,
    StorageError, WaitDecision,
};
