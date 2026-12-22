use std::fmt;
use std::sync::Arc;

use manifatura_core::{Record, Session, SessionId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::graph::{Flow, FlowCx, FlowError, Next, NodeId, OnChild, StepResult};

const START_RECORD: &str = "flow.start";
const STEP_RECORD: &str = "flow.step";
const SUSPENDED_RECORD: &str = "flow.suspended";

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

/// A run started: its number on this session, and its state in full.
#[derive(Serialize, Deserialize)]
struct Start {
    run: usize,
    state: Value,
}

/// A node finished. One record holds the move and what changed in the state, so a crash can't
/// keep one without the other.
#[derive(Serialize, Deserialize)]
struct Step {
    node: NodeId,
    next: Option<NodeId>,
    transitions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child_session: Option<SessionId>,
    #[serde(flatten)]
    change: Change,
}

/// What a node changed in the state: only the top-level fields that differ, or all of a state
/// that is no JSON object.
#[derive(Default, Serialize, Deserialize)]
struct Change {
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    set: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unset: Vec<String>,
    /// The whole state. Boxed in an array so a state of `null` is not read as none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replace: Option<[Value; 1]>,
}

impl Change {
    fn between(old: &Value, new: &Value) -> Self {
        let (Value::Object(old), Value::Object(new)) = (old, new) else {
            return Self {
                replace: (old != new).then(|| [new.clone()]),
                ..Self::default()
            };
        };
        Self {
            set: new
                .iter()
                .filter(|(k, v)| old.get(*k) != Some(v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            unset: old
                .keys()
                .filter(|k| !new.contains_key(*k))
                .cloned()
                .collect(),
            replace: None,
        }
    }

    fn apply(self, state: &mut Value) {
        if let Some([whole]) = self.replace {
            *state = whole;
        } else if let Value::Object(map) = state {
            for k in self.unset {
                map.remove(&k);
            }
            map.extend(self.set);
        }
    }
}

/// Where a run stands, as its records on the session's current branch leave it.
struct Progress {
    run: usize,
    current: Option<NodeId>,
    transitions: usize,
    state: Value,
}

fn json_error(e: serde_json::Error) -> FlowError {
    FlowError::Serialization(e.to_string())
}

/// Executes and resumes a [`Flow`] on a coordinator [`Session`].
pub struct FlowRunner<S> {
    flow: Flow<S>,
    max_transitions: Option<usize>,
    on_child: Option<OnChild>,
}

impl<S> Clone for FlowRunner<S> {
    fn clone(&self) -> Self {
        Self {
            flow: self.flow.clone(),
            max_transitions: self.max_transitions,
            on_child: self.on_child.clone(),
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
            on_child: None,
        }
    }

    /// Calls `f` with each child session a node opens, before it is prompted, so the app can
    /// follow it from its first event: the text an [`agent_node`](crate::Graph::agent_node)
    /// writes, as it writes it. A resumed node opens its child again. `f` should return at once;
    /// follow the session on a task.
    ///
    /// ```no_run
    /// # fn demo<S: Clone + serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static>(
    /// #     flow: manifatura_flow::Flow<S>) {
    /// use manifatura_core::Event;
    ///
    /// let runner = manifatura_flow::FlowRunner::new(flow).on_child(|node, child| {
    ///     if node.as_str() == "answer" {
    ///         let mut events = child.subscribe();
    ///         tokio::spawn(async move {
    ///             while let Ok(event) = events.recv().await {
    ///                 if let Event::TextDelta { text, .. } = event {
    ///                     print!("{text}");
    ///                 }
    ///             }
    ///         });
    ///     }
    /// });
    /// # }
    /// ```
    pub fn on_child(mut self, f: impl Fn(&NodeId, &Session) + Send + Sync + 'static) -> Self {
        self.on_child = Some(Arc::new(f));
        self
    }

    /// Limits the number of node executions before returning [`FlowError::MaxTransitions`].
    pub fn max_transitions(mut self, limit: usize) -> Self {
        self.max_transitions = Some(limit);
        self
    }

    /// Starts a new workflow run on `session` with `initial_state`. A session may hold several
    /// runs, one after another: each starts at the entry node, with child sessions of its own.
    ///
    /// Dropping the returned future aborts the child turn it waits for; continue with
    /// [`resume`](Self::resume).
    pub async fn run(
        &self,
        session: &Session,
        initial_state: S,
    ) -> Result<FlowOutcome<S>, FlowError> {
        let state = serde_json::to_value(&initial_state).map_err(json_error)?;
        let run = self.progress(session).await?.map_or(0, |p| p.run + 1);
        let start = Start { run, state };
        session.append_custom(START_RECORD, &start).await?;
        let progress = Progress {
            run,
            current: Some(self.flow.entry.clone()),
            transitions: 0,
            state: start.state,
        };
        self.drive(session, initial_state, progress, None).await
    }

    /// Resumes an existing workflow run on `session` from its latest committed state and progress.
    ///
    /// - Pass `Some(payload)` when resuming a `wait_node` ([`FlowSuspended::Gate`]).
    /// - Pass `None` when resuming after a crash, a child suspension ([`FlowSuspended::Child`]),
    ///   or a [`Session::branch`](manifatura_core::Session::branch) rewind.
    pub async fn resume(
        &self,
        session: &Session,
        gate_input: Option<Value>,
    ) -> Result<FlowOutcome<S>, FlowError> {
        let Some(progress) = self.progress(session).await? else {
            return Err(FlowError::NotInitialized);
        };
        let state = S::deserialize(&progress.state).map_err(json_error)?;
        self.drive(session, state, progress, gate_input).await
    }

    /// The latest run on the session's current branch, folded from its records.
    async fn progress(&self, session: &Session) -> Result<Option<Progress>, FlowError> {
        let mut progress = None;
        for entry in session.path().await? {
            let Record::Custom { kind, data } = entry.record else {
                continue;
            };
            match kind.as_str() {
                START_RECORD => {
                    let start: Start = serde_json::from_value(data).map_err(json_error)?;
                    progress = Some(Progress {
                        run: start.run,
                        current: Some(self.flow.entry.clone()),
                        transitions: 0,
                        state: start.state,
                    });
                }
                STEP_RECORD => {
                    let step: Step = serde_json::from_value(data).map_err(json_error)?;
                    if let Some(p) = &mut progress {
                        p.current = step.next;
                        p.transitions = step.transitions;
                        step.change.apply(&mut p.state);
                    }
                }
                _ => {}
            }
        }
        Ok(progress)
    }

    async fn drive(
        &self,
        session: &Session,
        mut state: S,
        mut progress: Progress,
        mut gate_input: Option<Value>,
    ) -> Result<FlowOutcome<S>, FlowError> {
        loop {
            let Some(node_id) = progress.current.clone() else {
                return Ok(FlowOutcome::Completed(state));
            };
            let Some(node) = self.flow.nodes.get(&node_id) else {
                return Err(FlowError::MissingNode(node_id));
            };
            if let Some(limit) = self.max_transitions
                && progress.transitions >= limit
            {
                return Err(FlowError::MaxTransitions { limit });
            }

            let snap = session.inspect().await?;
            let cx = FlowCx::new(
                session.clone(),
                node_id.clone(),
                progress.run,
                progress.transitions,
                snap.last_branch,
                self.on_child.clone(),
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
                    progress.transitions += 1;
                    progress.current = next_node.clone();
                    let new = serde_json::to_value(&state).map_err(json_error)?;
                    let step = Step {
                        node: node_id,
                        next: next_node,
                        transitions: progress.transitions,
                        child_session,
                        change: Change::between(&progress.state, &new),
                    };
                    session.append_custom(STEP_RECORD, &step).await?;
                    progress.state = new;
                }
                StepResult::SuspendedGate { kind, data } => {
                    let suspended = FlowSuspended::Gate {
                        node: node_id,
                        kind,
                        data,
                    };
                    session.append_custom(SUSPENDED_RECORD, &suspended).await?;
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
                    session.append_custom(SUSPENDED_RECORD, &suspended).await?;
                    return Ok(FlowOutcome::Suspended { state, suspended });
                }
            }
        }
    }
}
