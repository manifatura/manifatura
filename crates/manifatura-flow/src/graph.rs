use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::future::try_join_all;
use manifatura_core::{
    Abort, Agent, Error as CoreError, ModelRequest, OutputFormat, Reply, Role, Session, SessionId,
    StopReason, StreamEvent, TurnOutcome, schema_for,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Identifies a node inside a [`Graph`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NodeId(String);

impl NodeId {
    /// Creates a node identifier.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for NodeId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<String> for NodeId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where the workflow transitions after a node finishes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Next {
    /// Continue to the named node.
    Goto(NodeId),
    /// Finish the workflow cleanly.
    End,
}

impl Next {
    /// Shorthand for `Next::Goto(NodeId::from(id))`.
    pub fn goto(id: impl Into<NodeId>) -> Self {
        Self::Goto(id.into())
    }
}

/// Errors returned while building or running a workflow.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum FlowError {
    /// Underlying `manifatura-core` session or turn error.
    Core(CoreError),
    /// A graph referenced a node id that does not exist.
    MissingNode(NodeId),
    /// A node id was registered more than once.
    DuplicateNode(NodeId),
    /// Exceeded the configured `max_transitions` limit.
    MaxTransitions {
        /// The configured transition limit.
        limit: usize,
    },
    /// `FlowRunner::resume` was called on a session that has never been started with `run`.
    NotInitialized,
    /// A node handler returned an error.
    Node {
        /// The node that failed.
        node: NodeId,
        /// Why it failed.
        message: String,
    },
    /// Failed to serialize or deserialize workflow state.
    Serialization(String),
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core(e) => write!(f, "core error: {e}"),
            Self::MissingNode(id) => write!(f, "workflow node `{id}` not found"),
            Self::DuplicateNode(id) => write!(f, "duplicate workflow node `{id}`"),
            Self::MaxTransitions { limit } => {
                write!(f, "workflow exceeded max transitions ({limit})")
            }
            Self::NotInitialized => write!(f, "workflow session has not been started"),
            Self::Node { node, message } => write!(f, "workflow node `{node}` failed: {message}"),
            Self::Serialization(m) => write!(f, "workflow state serialization error: {m}"),
        }
    }
}

impl std::error::Error for FlowError {}

impl From<CoreError> for FlowError {
    fn from(e: CoreError) -> Self {
        Self::Core(e)
    }
}

/// Context passed to node and branch handlers while executing inside a [`FlowRunner`](crate::FlowRunner).
#[derive(Clone)]
pub struct FlowCx {
    session: Session,
    node: NodeId,
    transition: usize,
    last_branch: Option<String>,
}

impl fmt::Debug for FlowCx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlowCx")
            .field("session", self.session.id())
            .field("node", &self.node)
            .field("transition", &self.transition)
            .field("last_branch", &self.last_branch)
            .finish()
    }
}

impl FlowCx {
    pub(crate) fn new(
        session: Session,
        node: NodeId,
        transition: usize,
        last_branch: Option<String>,
    ) -> Self {
        Self {
            session,
            node,
            transition,
            last_branch,
        }
    }

    /// The coordinator session backing this workflow run.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// The id of the currently executing node.
    pub fn node(&self) -> &NodeId {
        &self.node
    }

    /// The 0-based transition index of this node execution.
    pub fn transition(&self) -> usize {
        self.transition
    }

    /// Derives a path-safe, deterministic child [`SessionId`] scoped to this workflow session,
    /// node, transition index, current branch watermark, and `suffix`.
    ///
    /// - Crashes or suspensions inside the same node transition derive the exact same child id, so
    ///   resuming reattaches cleanly to the in-progress child session.
    /// - Later loop iterations (higher `transition`) and rewound branches (different `last_branch`)
    ///   derive distinct child ids automatically.
    pub fn child_id(&self, suffix: &str) -> SessionId {
        let branch_part = match &self.last_branch {
            Some(b) => safe_part(b),
            None => "root".to_string(),
        };
        let node_part = safe_part(self.node.as_str());
        let suffix_part = safe_part(suffix);
        if suffix_part.is_empty() {
            SessionId::from(format!(
                "{}.{}-{}-{}",
                self.session.id().as_str(),
                node_part,
                self.transition,
                branch_part
            ))
        } else {
            SessionId::from(format!(
                "{}.{}-{}-{}-{}",
                self.session.id().as_str(),
                node_part,
                self.transition,
                branch_part,
                suffix_part
            ))
        }
    }

    /// Opens (or reopens on resume) a deterministic child session running `agent`.
    pub async fn child(&self, agent: &Agent, suffix: &str) -> Result<Session, FlowError> {
        let id = self.child_id(suffix);
        Ok(self.session.child(agent, id).await?)
    }
}

pub(crate) fn safe_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn short_type_name<T>() -> String {
    let full = std::any::type_name::<T>();
    let base = full.split('<').next().unwrap_or(full);
    let short = base.rsplit("::").next().unwrap_or("output");
    let safe: String = short
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "output".into()
    } else {
        safe
    }
}

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) enum StepResult {
    Advance {
        next: Next,
        child_session: Option<SessionId>,
    },
    SuspendedChild {
        child_session: SessionId,
        kind: String,
        data: Value,
    },
    SuspendedGate {
        kind: String,
        data: Value,
    },
}

type StepHandler<S> = Arc<
    dyn for<'a> Fn(FlowCx, &'a mut S, Option<Value>) -> BoxFuture<'a, Result<StepResult, FlowError>>
        + Send
        + Sync,
>;

pub(crate) struct NodeDef<S> {
    pub(crate) is_wait: bool,
    pub(crate) run: StepHandler<S>,
}

type BranchFn<S, B> = Arc<dyn Fn(FlowCx, S) -> BoxFuture<'static, Result<B, String>> + Send + Sync>;

/// One concurrent branch in a [`Graph::parallel`] node.
pub struct Branch<S, B> {
    name: String,
    run: BranchFn<S, B>,
}

impl<S, B> fmt::Debug for Branch<S, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Branch")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl<S, B> Branch<S, B>
where
    S: Clone + Send + Sync + 'static,
    B: Send + 'static,
{
    /// Creates a named concurrent branch that receives a cloned state snapshot and returns `B`.
    pub fn new<F, Fut>(name: impl Into<String>, f: F) -> Self
    where
        F: Fn(FlowCx, S) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<B, String>> + Send + 'static,
    {
        Self {
            name: name.into(),
            run: Arc::new(move |cx, state| Box::pin(f(cx, state))),
        }
    }
}

/// Builder for a typed, deterministic workflow [`Flow`].
pub struct Graph<S> {
    entry: NodeId,
    nodes: BTreeMap<NodeId, NodeDef<S>>,
    duplicate: Option<NodeId>,
}

impl<S> fmt::Debug for Graph<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Graph")
            .field("entry", &self.entry)
            .field("nodes", &self.nodes.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl<S> Graph<S>
where
    S: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    /// Starts a new graph whose execution begins at `entry`.
    pub fn new(entry: impl Into<NodeId>) -> Self {
        Self {
            entry: entry.into(),
            nodes: BTreeMap::new(),
            duplicate: None,
        }
    }

    fn insert_node(&mut self, id: NodeId, def: NodeDef<S>) {
        if self.nodes.contains_key(&id) && self.duplicate.is_none() {
            self.duplicate = Some(id.clone());
        }
        self.nodes.insert(id, def);
    }

    /// Adds a deterministic async Rust node that transforms `S` and returns `(S, Next)`.
    pub fn node<F, Fut>(mut self, id: impl Into<NodeId>, handler: F) -> Self
    where
        F: Fn(FlowCx, S) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(S, Next), String>> + Send + 'static,
    {
        let id = id.into();
        let node_id = id.clone();
        let handler = Arc::new(handler);
        self.insert_node(
            id,
            NodeDef {
                is_wait: false,
                run: Arc::new(move |cx, state, _| {
                    let handler = handler.clone();
                    let node_id = node_id.clone();
                    let owned = state.clone();
                    Box::pin(async move {
                        let (updated, next) =
                            handler(cx, owned)
                                .await
                                .map_err(|message| FlowError::Node {
                                    node: node_id,
                                    message,
                                })?;
                        *state = updated;
                        Ok(StepResult::Advance {
                            next,
                            child_session: None,
                        })
                    })
                }),
            },
        );
        self
    }

    /// Adds an agent node running `agent` inside a deterministic child session.
    ///
    /// - On first entry, prompts the child session with `prompt(&S)`.
    /// - On resume after a crash or child suspension (for example, `manifatura-durable`),
    ///   reattaches to the same child session and calls `child.resume()`.
    /// - If the child returns `TurnOutcome::Suspended`, the workflow suspends as
    ///   [`FlowSuspended::Child`](crate::FlowSuspended::Child) until resumed.
    /// - Once the child finishes with a [`Reply`], calls `apply(&mut S, reply)` to update state
    ///   and pick the [`Next`] transition.
    pub fn agent_node<P, A>(
        mut self,
        id: impl Into<NodeId>,
        agent: Agent,
        prompt: P,
        apply: A,
    ) -> Self
    where
        P: Fn(&S) -> String + Send + Sync + 'static,
        A: Fn(&mut S, Reply) -> Result<Next, String> + Send + Sync + 'static,
    {
        let id = id.into();
        let node_id = id.clone();
        let agent = Arc::new(agent);
        let prompt = Arc::new(prompt);
        let apply = Arc::new(apply);
        self.insert_node(
            id,
            NodeDef {
                is_wait: false,
                run: Arc::new(move |cx, state, _| {
                    let node_id = node_id.clone();
                    let agent = agent.clone();
                    let prompt = prompt.clone();
                    let apply = apply.clone();
                    Box::pin(async move {
                        let child = cx.child(&agent, "agent").await?;
                        let child_id = child.id().clone();
                        let snap = child.inspect().await?;
                        let outcome = if snap.entry_count == 0 {
                            let text = prompt(state);
                            child.prompt(text).await?.wait().await?
                        } else if !snap.unanswered_calls.is_empty()
                            || matches!(
                                snap.last_role,
                                Some(Role::User | Role::Tool | Role::System)
                            )
                        {
                            child.resume().await?.wait().await?
                        } else {
                            // Already finished on an earlier attempt (e.g. crash before coordinator
                            // wrote its step record): `resume()` returns the stored reply cleanly.
                            child.resume().await?.wait().await?
                        };
                        match outcome {
                            TurnOutcome::Replied(reply) => {
                                let next =
                                    apply(state, reply).map_err(|message| FlowError::Node {
                                        node: node_id,
                                        message,
                                    })?;
                                Ok(StepResult::Advance {
                                    next,
                                    child_session: Some(child_id),
                                })
                            }
                            TurnOutcome::Suspended(s) => Ok(StepResult::SuspendedChild {
                                child_session: child_id,
                                kind: s.kind,
                                data: s.data,
                            }),
                            other => Err(FlowError::Node {
                                node: node_id,
                                message: format!("unexpected turn outcome: {other}"),
                            }),
                        }
                    })
                }),
            },
        );
        self
    }

    /// Adds a single-shot structured model node (no agent loop) that calls the runtime's
    /// `Provider` with `T`'s derived [`JsonSchema`], parses `T`, and passes it to
    /// `apply(&mut S, T) -> Result<Next, String>`.
    pub fn model_node<T, R, A>(mut self, id: impl Into<NodeId>, build_req: R, apply: A) -> Self
    where
        T: DeserializeOwned + JsonSchema + Send + 'static,
        R: Fn(&S) -> ModelRequest + Send + Sync + 'static,
        A: Fn(&mut S, T) -> Result<Next, String> + Send + Sync + 'static,
    {
        let id = id.into();
        let node_id = id.clone();
        let build_req = Arc::new(build_req);
        let apply = Arc::new(apply);
        self.insert_node(
            id,
            NodeDef {
                is_wait: false,
                run: Arc::new(move |cx, state, _| {
                    let node_id = node_id.clone();
                    let build_req = build_req.clone();
                    let apply = apply.clone();
                    Box::pin(async move {
                        let mut req = build_req(state);
                        if req.output.is_none() {
                            let name = short_type_name::<T>();
                            req.output = Some(OutputFormat::json_schema(name, schema_for::<T>()));
                        }
                        let provider = cx.session().runtime().provider().clone();
                        let mut stream = provider.stream(req, Abort::new());
                        let mut done = None;
                        while let Some(ev) = stream.next().await {
                            if let StreamEvent::Done(resp) = ev {
                                done = Some(resp);
                            }
                        }
                        let resp = done.ok_or_else(|| FlowError::Node {
                            node: node_id.clone(),
                            message: "provider stream ended without a final response".into(),
                        })?;
                        match &resp.stop {
                            StopReason::Error(e) => {
                                return Err(FlowError::Node {
                                    node: node_id,
                                    message: e.message.clone(),
                                });
                            }
                            StopReason::Aborted => {
                                return Err(FlowError::Node {
                                    node: node_id,
                                    message: "model call aborted".into(),
                                });
                            }
                            _ => {}
                        }
                        let raw = resp.message.text();
                        let value: T =
                            serde_json::from_str(raw.trim()).map_err(|e| FlowError::Node {
                                node: node_id.clone(),
                                message: format!("structured output did not parse: {e}"),
                            })?;
                        let next = apply(state, value).map_err(|message| FlowError::Node {
                            node: node_id,
                            message,
                        })?;
                        Ok(StepResult::Advance {
                            next,
                            child_session: None,
                        })
                    })
                }),
            },
        );
        self
    }

    /// Adds a human or external wait gate.
    ///
    /// - When reached with no gate input, calls `suspend(&S) -> (kind, data)` and pauses the
    ///   workflow cleanly as [`FlowSuspended::Gate`](crate::FlowSuspended::Gate).
    /// - When resumed via `FlowRunner::resume(&session, Some(payload))`, calls
    ///   `on_resume(&mut S, payload)` to update state and return the [`Next`] transition.
    pub fn wait_node<Susp, Res>(
        mut self,
        id: impl Into<NodeId>,
        suspend: Susp,
        on_resume: Res,
    ) -> Self
    where
        Susp: Fn(&S) -> (String, Value) + Send + Sync + 'static,
        Res: Fn(&mut S, Value) -> Result<Next, String> + Send + Sync + 'static,
    {
        let id = id.into();
        let node_id = id.clone();
        let suspend = Arc::new(suspend);
        let on_resume = Arc::new(on_resume);
        self.insert_node(
            id,
            NodeDef {
                is_wait: true,
                run: Arc::new(move |_cx, state, gate_input| {
                    let node_id = node_id.clone();
                    let suspend = suspend.clone();
                    let on_resume = on_resume.clone();
                    Box::pin(async move {
                        match gate_input {
                            None => {
                                let (kind, data) = suspend(state);
                                Ok(StepResult::SuspendedGate { kind, data })
                            }
                            Some(payload) => {
                                let next = on_resume(state, payload).map_err(|message| {
                                    FlowError::Node {
                                        node: node_id,
                                        message,
                                    }
                                })?;
                                Ok(StepResult::Advance {
                                    next,
                                    child_session: None,
                                })
                            }
                        }
                    })
                }),
            },
        );
        self
    }

    /// Adds a fan-out/fan-in node that runs `branches` concurrently against cloned snapshots of `S`,
    /// then merges their outputs (in branch order) via `join(&mut S, Vec<B>) -> Result<Next, String>`.
    pub fn parallel<B, J>(
        mut self,
        id: impl Into<NodeId>,
        branches: Vec<Branch<S, B>>,
        join: J,
    ) -> Self
    where
        B: Send + 'static,
        J: Fn(&mut S, Vec<B>) -> Result<Next, String> + Send + Sync + 'static,
    {
        let id = id.into();
        let node_id = id.clone();
        let branches = Arc::new(branches);
        let join = Arc::new(join);
        self.insert_node(
            id,
            NodeDef {
                is_wait: false,
                run: Arc::new(move |cx, state, _| {
                    let node_id = node_id.clone();
                    let branches = branches.clone();
                    let join = join.clone();
                    Box::pin(async move {
                        let snapshot = state.clone();
                        let futs = branches.iter().map(|b| {
                            let b_cx = FlowCx::new(
                                cx.session.clone(),
                                NodeId::from(format!("{}.{}", cx.node.as_str(), b.name)),
                                cx.transition,
                                cx.last_branch.clone(),
                            );
                            let run = b.run.clone();
                            let s = snapshot.clone();
                            let n = node_id.clone();
                            async move {
                                run(b_cx, s)
                                    .await
                                    .map_err(|message| FlowError::Node { node: n, message })
                            }
                        });
                        let outputs = try_join_all(futs).await?;
                        let next = join(state, outputs).map_err(|message| FlowError::Node {
                            node: node_id,
                            message,
                        })?;
                        Ok(StepResult::Advance {
                            next,
                            child_session: None,
                        })
                    })
                }),
            },
        );
        self
    }

    /// Validates and builds the immutable [`Flow`].
    pub fn build(self) -> Result<Flow<S>, FlowError> {
        if let Some(dup) = self.duplicate {
            return Err(FlowError::DuplicateNode(dup));
        }
        if !self.nodes.contains_key(&self.entry) {
            return Err(FlowError::MissingNode(self.entry));
        }
        Ok(Flow {
            entry: self.entry,
            nodes: Arc::new(self.nodes),
        })
    }
}

/// A validated, immutable workflow graph ready to run with [`FlowRunner`](crate::FlowRunner).
pub struct Flow<S> {
    pub(crate) entry: NodeId,
    pub(crate) nodes: Arc<BTreeMap<NodeId, NodeDef<S>>>,
}

impl<S> Clone for Flow<S> {
    fn clone(&self) -> Self {
        Self {
            entry: self.entry.clone(),
            nodes: self.nodes.clone(),
        }
    }
}

impl<S> fmt::Debug for Flow<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Flow")
            .field("entry", &self.entry)
            .field("nodes", &self.nodes.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl<S> Flow<S> {
    /// The workflow's entry node id.
    pub fn entry(&self) -> &NodeId {
        &self.entry
    }

    /// Returns `true` if a node with `id` is registered in this workflow.
    pub fn has_node(&self, id: &NodeId) -> bool {
        self.nodes.contains_key(id)
    }
}
