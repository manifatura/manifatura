//! Durable execution for manifatura: turns that survive a crash, calls that never run twice
//! unasked, and approvals that outlive the process.
//!
//! [`Durable`] keeps each call of `manifatura-actions`' [`Actions`](manifatura_actions::Actions)
//! runner in [`Storage`]: the conversation stays in the session's
//! [`Store`](manifatura_core::Store), the calls in flight and the waits on them here.
//! [`DurableActions::durable`] adds it to an app's `Actions`, whose rules then ask through it;
//! [`Recovery`] says what happens to a call a crash cut short.
//!
//! ```no_run
//! # async fn demo(provider: impl manifatura_core::Provider + 'static, store: impl manifatura_core::Store + 'static) -> Result<(), manifatura_core::Error> {
//! use manifatura_actions::{Actions, ask};
//! use manifatura_core::{Agent, Runtime, SessionId};
//! use manifatura_durable::{Durable, DurableActions, FileStorage, Recovery};
//!
//! let durable = Durable::from(FileStorage::open(".durable").unwrap())
//!     // Safe to run again after a crash; anything else waits for a person.
//!     .recovery(Recovery::new().retry(["read", "grep", "glob"]));
//! let approvals = durable.approvals();
//!
//! let rt = Runtime::builder()
//!     .provider(provider)
//!     .store(store) // one that outlives the process too
//!     .runner(Actions::new().authorize(ask(["exec_command"])).durable(durable))
//!     .build();
//! let session = rt.session(&Agent::new("Be helpful."), SessionId::from("job-1"));
//! let outcome = session.prompt("Clean up the build").await?.wait().await?;
//! if let Some(wait) = outcome.into_suspended() {
//!     // Later, from any process:
//!     approvals.allow(wait.data["token"].as_str().unwrap()).await.unwrap();
//!     session.resume().await?.wait().await?;
//! }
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
pub use durable::{Durable, DurableActions, Recovery, Resume, Resuming, VersionChange};
pub use storage::{
    BatchKey, CallEntry, CallRecord, FileStorage, MemoryStorage, PendingWait, ShownQuestion,
    Storage, StorageError, WaitDecision,
};
