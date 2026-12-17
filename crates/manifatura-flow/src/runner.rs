use std::fmt;

use manifatura_core::{Session, SessionId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::graph::{Flow, FlowCx, FlowError, Next, NodeId, StepResult};

const STATE_KEY: &str = "flow.state";
const CURSOR_KEY: &str = "flow.cursor";
const STEP_RECORD: &str = "flow.step";

/// Why a workflow run paused cleanly without failing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FlowSuspended {
    /// Paused at a `wait_node` waiting for `FlowRunner::resume(&session, Some(payload))`.
    Gate {
        /// The `wait_node` id.
        node: NodeId,
        /// Gate kind returned by the node's suspend function.
        kind: String,
        /// Structured context attached to the wait gate.
        data: Value,
    },
    /// Paused inside an `agent_node` because the child session's turn returned
    /// `TurnOutcome::Suspended`. Answer the child's durable wait, then call
    /// `FlowRunner::resume(&session, None)`.
    Child {
        /// The `agent_node` id.
        node: NodeId,
        /// The deterministic child session id that is suspended.
        child_session: SessionId,
        /// The child turn's suspension kind.
        kind: String,
        /// The child turn's suspension payload.
        data: Value,
    },
}

/// The non-error result of [`FlowRunner::run`] or [`FlowRunner::resume`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum FlowOutcome<S> {
    /// The workflow reached [`Next::End`] with final state `S`.
    Completed(S),
    /// The workflow paused cleanly and can be continued with [`FlowRunner::resume`].
    Suspended {
        /// The latest committed workflow state.
        state: S,
        /// Details about why the workflow paused.
        suspended: FlowSuspended,
    },
}

impl<S> FlowOutcome<S> {
    /// The final state if completed.
    pub fn completed(&self) -> Option<&S> {
        match self {
            Self::Completed(s) => Some(s),
            Self::Suspended { .. } => None,
        }
    }

    /// Unwraps the final state if completed.
    pub fn into_completed(self) -> Option<S> {
        match self {
            Self::Completed(s) => Some(s),
            Self::Suspended { .. } => None,
        }
    }

    /// The suspension details if suspended.
    pub fn suspended(&self) -> Option<&FlowSuspended> {
        match self {
            Self::Suspended { suspended, .. } => Some(suspended),
            Self::Completed(_) => None,
        }
    }

    /// Unwraps the suspension details if suspended.
    pub fn into_suspended(self) -> Option<FlowSuspended> {
        match self {
            Self::Suspended { suspended, .. } => Some(suspended),
            Self::Completed(_) => None,
        }
    }

    /// The latest workflow state, whether completed or suspended.
    pub fn state(&self) -> &S {
        match self {
            Self::Completed(s) | Self::Suspended { state: s, .. } => s,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Cursor {
    current: Option<NodeId>,
    transitions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suspended: Option<FlowSuspended>,
}

/// Executes and resumes a [`Flow`] on a coordinator [`Session`].
pub struct FlowRunner<S> {
    flow: Flow<S>,
    max_transitions: Option<usize>,
}

impl<S> Clone for FlowRunner<S> {
    fn clone(&self) -> Self {
        Self {
            flow: self.flow.clone(),
            max_transitions: self.max_transitions,
        }
    }
}

impl<S> fmt::Debug for FlowRunner<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlowRunner")
            .field("flow", &self.flow)
            .field("max_transitions", &self.max_transitions)
            .finish()
    }
}

impl<S> FlowRunner<S>
where
    S: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    /// Creates a runner for `flow` with no transition limit.
    pub fn new(flow: Flow<S>) -> Self {
        Self {
            flow,
            max_transitions: None,
        }
    }

    /// Limits the number of node executions before returning [`FlowError::MaxTransitions`].
    pub fn max_transitions(mut self, limit: usize) -> Self {
        self.max_transitions = Some(limit);
        self
    }

    /// Starts a new workflow run on `session` with `initial_state`.
    pub async fn run(
        &self,
        session: &Session,
        initial_state: S,
    ) -> Result<FlowOutcome<S>, FlowError> {
        let cursor = Cursor {
            current: Some(self.flow.entry.clone()),
            transitions: 0,
            suspended: None,
        };
        session.set_state(STATE_KEY, &initial_state).await?;
        session.set_state(CURSOR_KEY, &cursor).await?;
        self.drive(session, initial_state, cursor, None).await
    }

    /// Resumes an existing workflow run on `session` from its latest committed state and cursor.
    ///
    /// - Pass `Some(payload)` when resuming a `wait_node` ([`FlowSuspended::Gate`]).
    /// - Pass `None` when resuming after a crash, a child suspension ([`FlowSuspended::Child`]),
    ///   or a [`Session::branch`](manifatura_core::Session::branch) rewind.
    pub async fn resume(
        &self,
        session: &Session,
        gate_input: Option<Value>,
    ) -> Result<FlowOutcome<S>, FlowError> {
        let Some(state) = session.state::<S>(STATE_KEY).await? else {
            return Err(FlowError::NotInitialized);
        };
        let Some(cursor) = session.state::<Cursor>(CURSOR_KEY).await? else {
            return Err(FlowError::NotInitialized);
        };
        self.drive(session, state, cursor, gate_input).await
    }

    async fn drive(
        &self,
        session: &Session,
        mut state: S,
        mut cursor: Cursor,
        mut gate_input: Option<Value>,
    ) -> Result<FlowOutcome<S>, FlowError> {
        loop {
            let Some(node_id) = cursor.current.clone() else {
                return Ok(FlowOutcome::Completed(state));
            };
            let Some(node) = self.flow.nodes.get(&node_id) else {
                return Err(FlowError::MissingNode(node_id));
            };
            if let Some(limit) = self.max_transitions
                && cursor.transitions >= limit
            {
                return Err(FlowError::MaxTransitions { limit });
            }

            let snap = session.inspect().await?;
            let cx = FlowCx::new(
                session.clone(),
                node_id.clone(),
                cursor.transitions,
                snap.last_branch,
            );

            let input_for_node = if node.is_wait {
                gate_input.take()
            } else {
                None
            };

            match (node.run)(cx, &mut state, input_for_node).await? {
                StepResult::Advance {
                    next,
                    child_session,
                } => {
                    let next_node = match &next {
                        Next::Goto(id) => {
                            if !self.flow.nodes.contains_key(id) {
                                return Err(FlowError::MissingNode(id.clone()));
                            }
                            Some(id.clone())
                        }
                        Next::End => None,
                    };
                    cursor.transitions += 1;
                    cursor.current = next_node.clone();
                    cursor.suspended = None;

                    session.set_state(STATE_KEY, &state).await?;
                    session.set_state(CURSOR_KEY, &cursor).await?;
                    session
                        .append_custom(
                            STEP_RECORD,
                            json!({
                                "node": node_id,
                                "next": next_node,
                                "transitions": cursor.transitions,
                                "child_session": child_session,
                            }),
                        )
                        .await?;
                }
                StepResult::SuspendedGate { kind, data } => {
                    let suspended = FlowSuspended::Gate {
                        node: node_id,
                        kind,
                        data,
                    };
                    cursor.suspended = Some(suspended.clone());
                    session.set_state(CURSOR_KEY, &cursor).await?;
                    return Ok(FlowOutcome::Suspended { state, suspended });
                }
                StepResult::SuspendedChild {
                    child_session,
                    kind,
                    data,
                } => {
                    let suspended = FlowSuspended::Child {
                        node: node_id,
                        child_session,
                        kind,
                        data,
                    };
                    cursor.suspended = Some(suspended.clone());
                    session.set_state(CURSOR_KEY, &cursor).await?;
                    return Ok(FlowOutcome::Suspended { state, suspended });
                }
            }
        }
    }
}
