//! Deterministic workflow orchestration for [`manifatura_core`]: typed state-machine graphs with
//! deterministic Rust steps, isolated agent child sessions, parallel fan-out/fan-in, and
//! process-surviving human/external wait gates.
//!
//! A workflow run uses a coordinator [`Session`](manifatura_core::Session) in the same
//! [`Store`](manifatura_core::Store) as regular sessions:
//! - Typed workflow state `S` and the execution cursor ride on `Record::State`, so
//!   [`Session::branch`](manifatura_core::Session::branch) rewinds both state and cursor together.
//! - Completed step records ride on `Record::Custom("flow.step", ...)`.
//! - `agent_node` spawns deterministic child sessions via `Session::child(&agent, id)`, so crashes
//!   or `manifatura-durable` suspensions reattach to the exact child session on resume.
//!
//! ```no_run
//! # async fn demo(rt: manifatura_core::Runtime) -> Result<(), manifatura_flow::FlowError> {
//! use manifatura_core::{Agent, SessionId};
//! use manifatura_flow::{FlowRunner, Graph, Next};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Clone, Debug, Default, Serialize, Deserialize)]
//! struct State {
//!     draft: String,
//!     approved: bool,
//! }
//!
//! let flow = Graph::<State>::new("draft")
//!     .node("draft", |_cx, mut s: State| async move {
//!         s.draft = "v1".into();
//!         Ok((s, Next::goto("approve")))
//!     })
//!     .wait_node(
//!         "approve",
//!         |s: &State| ("review".into(), serde_json::json!({ "draft": s.draft })),
//!         |s: &mut State, input| {
//!             s.approved = input["ok"].as_bool().unwrap_or(false);
//!             Ok(Next::End)
//!         },
//!     )
//!     .build()?;
//!
//! let coord = rt.session(&Agent::new("flow"), SessionId::from("wf-1"));
//! let runner = FlowRunner::new(flow).max_transitions(10);
//! let outcome = runner.run(&coord, State::default()).await?;
//! # let _ = outcome;
//! # Ok(()) }
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod graph;
mod runner;

pub use graph::{Branch, Flow, FlowCx, FlowError, Graph, Next, NodeId};
pub use runner::{FlowOutcome, FlowRunner, FlowSuspended};
