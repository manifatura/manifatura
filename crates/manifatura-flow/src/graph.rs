use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::future::join_all;
use manifatura_core::{
    Abort, Agent, Error as CoreError, Message, ModelRequest, OutputFormat, Record, Reply, Role,
    Session, SessionId, StopReason, TurnOutcome, hook, schema_for,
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

/// What an [`agent_node`](Graph::agent_node) asks its agent: a text, after any earlier messages it
/// should know of. A string is a prompt without any.
///
/// ```
/// use manifatura_core::Message;
/// use manifatura_flow::Prompt;
///
/// let earlier = vec![Message::user("We ship on Friday."), Message::assistant("Noted.")];
/// let prompt = Prompt::from("When do we ship?").after(earlier);
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Prompt {
    text: String,
    history: Vec<Message>,
}

impl Prompt {
    /// Puts `history`, such as [`Session::history`](manifatura_core::Session::history) of a
    /// conversation, before the prompt in every request of the node. The child session doesn't
    /// record it.
    pub fn after(mut self, history: Vec<Message>) -> Self {
        self.history = history;
        self
    }
}

impl<T: Into<String>> From<T> for Prompt {
    fn from(text: T) -> Self {
        Self {
            text: text.into(),
            history: Vec::new(),
        }
    }
}

/// Told of each child session as it opens.
pub(crate) type OnChild = Arc<dyn Fn(&NodeId, &Session) + Send + Sync>;

/// Context passed to node and branch handlers while executing inside a [`FlowRunner`](crate::FlowRunner).
#[derive(Clone)]
pub struct FlowCx {
    session: Session,
    node: NodeId,
    run: usize,
    transition: usize,
    last_branch: Option<String>,
    on_child: Option<OnChild>,
}

impl fmt::Debug for FlowCx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlowCx")
            .field("session", self.session.id())
            .field("node", &self.node)
            .field("run", &self.run)
            .field("transition", &self.transition)
            .field("last_branch", &self.last_branch)
            .finish()
    }
}

impl FlowCx {
    pub(crate) fn new(
        session: Session,
        node: NodeId,
        run: usize,
        transition: usize,
        last_branch: Option<String>,
        on_child: Option<OnChild>,
    ) -> Self {
        Self {
            session,
            node,
            run,
            transition,
            last_branch,
            on_child,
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

    /// Which run of the workflow on this session this is, from 0: each
    /// [`FlowRunner::run`](crate::FlowRunner::run) starts the next.
    pub fn run(&self) -> usize {
        self.run
    }

    /// The 0-based transition index of this node execution.
    pub fn transition(&self) -> usize {
        self.transition
    }

    /// Derives a path-safe, deterministic child [`SessionId`] scoped to this workflow session,
    /// node, run, transition index, current branch watermark, and `suffix`.
    ///
    /// - Crashes or suspensions inside the same node transition derive the exact same child id, so
    ///   resuming reattaches cleanly to the in-progress child session.
    /// - Later runs (higher `run`), loop iterations (higher `transition`) and rewound branches (different `last_branch`)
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
                "{}.{}-{}-{}-{}",
                self.session.id().as_str(),
                node_part,
                self.run,
                self.transition,
                branch_part
            ))
        } else {
            SessionId::from(format!(
                "{}.{}-{}-{}-{}-{}",
                self.session.id().as_str(),
                node_part,
                self.run,
                self.transition,
                branch_part,
                suffix_part
            ))
        }
    }

    /// Opens (or reopens on resume) a deterministic child session running `agent`, and tells
    /// [`FlowRunner::on_child`](crate::FlowRunner::on_child) of it.
    pub async fn child(&self, agent: &Agent, suffix: &str) -> Result<Session, FlowError> {
        let id = self.child_id(suffix);
        let child = self.session.child(agent, id).await?;
        if let Some(on_child) = &self.on_child {
            on_child(&self.node, &child);
        }
        Ok(child)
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

/// Aborts a child's turn when the future driving it is dropped: a dropped run stops its work
/// instead of leaving a model call or a tool running with nobody waiting.
struct AbortOnDrop(Option<Abort>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(abort) = self.0.take() {
            abort.abort();
        }
    }
}

/// Prompts a new child, or continues one an earlier attempt left, and waits for its turn.
async fn drive_child(
    child: &Session,
    prompt: impl FnOnce() -> String,
) -> Result<TurnOutcome, CoreError> {
    let snap = child.inspect().await?;
    if snap.last_role == Some(Role::Assistant) && snap.unanswered_calls.is_empty() {
        // A reply cut off by an abort is recorded as far as it got. It is no answer: go back to
        // before it, so the model is asked again.
        let path = child.path().await?;
        let at = path
            .iter()
            .rposition(|e| matches!(e.record, Record::Message { .. }));
        let finished = at.is_some_and(|i| {
            path[i + 1..].iter().any(|e| {
                matches!(&e.record, Record::ModelCall { call } if call.stop != StopReason::Aborted)
            })
        });
        if let Some(i) = at.filter(|_| !finished) {
            child.branch(path[i].parent_id.clone()).await?;
        }
    }
    let turn = if snap.last_role.is_none() {
        child.prompt(prompt()).await?
    } else {
        // A finished child returns its stored reply without calling the model.
        child.resume().await?
    };
    let mut guard = AbortOnDrop(Some(turn.abort_handle()));
    let outcome = turn.wait().await;
    guard.0 = None;
    outcome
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

/// An agent whose one model call sends `req`.
fn request_agent(req: ModelRequest) -> Agent {
    let mut agent = Agent::new(req.system.clone()).model(req.model.clone());
    if let Some(n) = req.max_tokens {
        agent = agent.max_tokens(n);
    }
    if let Some(effort) = req.reasoning {
        agent = agent.reasoning(effort);
    }
    let messages = req.messages;
    let output = req.output;
    agent
        .on(move |mut e: hook::Context, _| {
            e.messages = messages.clone();
            async move { e }
        })
        .on(move |mut e: hook::Request, _| {
            e.request.output = output.clone();
            async move { e }
        })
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

    /// Adds an agent node, which runs an agent in a deterministic child session.
    ///
    /// - `agent(&S)` makes the agent, so its instructions, model and tools can follow the state.
    ///   It is made again on resume: make the same one from the same state.
    /// - On first entry, prompts the child session with `prompt(&S)`: a string, or a [`Prompt`]
    ///   with earlier messages the agent should know of. A child starts with none of its own.
    /// - On resume after a crash or child suspension (for example, `manifatura-durable`),
    ///   reattaches to the same child session and calls `child.resume()`.
    /// - Dropping the run aborts the child's turn; a reply it cut off is asked for again on
    ///   resume.
    /// - If the child returns `TurnOutcome::Suspended`, the workflow suspends as
    ///   [`FlowSuspended::Child`](crate::FlowSuspended::Child) until resumed.
    /// - Once the child finishes with a [`Reply`], calls `apply(&mut S, reply)` to update state
    ///   and pick the [`Next`] transition.
    pub fn agent_node<G, P, Q, A>(
        mut self,
        id: impl Into<NodeId>,
        agent: G,
        prompt: P,
        apply: A,
    ) -> Self
    where
        G: Fn(&S) -> Agent + Send + Sync + 'static,
        P: Fn(&S) -> Q + Send + Sync + 'static,
        Q: Into<Prompt>,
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
                        let Prompt { text, history } = prompt(state).into();
                        let mut agent = agent(state);
                        if !history.is_empty() {
                            agent = agent.on(move |mut e: hook::Context, _| {
                                e.messages.splice(0..0, history.iter().cloned());
                                async move { e }
                            });
                        }
                        let child = cx.child(&agent, "agent").await?;
                        let child_id = child.id().clone();
                        let outcome = drive_child(&child, || text).await?;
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

    /// Adds a single-shot structured model node: one model call with `T`'s derived
    /// [`JsonSchema`], whose reply is parsed as `T` and passed to
    /// `apply(&mut S, T) -> Result<Next, String>`.
    ///
    /// The call runs as the turn of a child session with no tools, so the runtime's hooks see it
    /// as they see any other: retries, budgets and tracing apply, and its usage is recorded. A
    /// reply that does not parse, or that `apply` refuses, fails the node; resuming asks the
    /// model again. A request that offers tools fails the node: use
    /// [`agent_node`](Self::agent_node).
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
                        let fail = |message: String| FlowError::Node {
                            node: node_id.clone(),
                            message,
                        };
                        if !req.tools.is_empty() {
                            return Err(fail("a model node offers no tools".into()));
                        }
                        if req.output.is_none() {
                            let name = short_type_name::<T>();
                            req.output = Some(OutputFormat::json_schema(name, schema_for::<T>()));
                        }
                        let text = req
                            .messages
                            .iter()
                            .rfind(|m| m.role == Role::User)
                            .map(|m| m.text())
                            .unwrap_or_default();
                        let child = cx.child(&request_agent(req), "model").await?;
                        let reply = match drive_child(&child, || text).await? {
                            TurnOutcome::Replied(reply) => reply,
                            TurnOutcome::Suspended(s) => {
                                return Ok(StepResult::SuspendedChild {
                                    child_session: child.id().clone(),
                                    kind: s.kind,
                                    data: s.data,
                                });
                            }
                            other => return Err(fail(format!("unexpected turn outcome: {other}"))),
                        };
                        let applied = serde_json::from_str(reply.text.trim())
                            .map_err(|e| format!("structured output did not parse: {e}"))
                            .and_then(|value: T| apply(state, value));
                        let next = match applied {
                            Ok(next) => next,
                            Err(message) => {
                                // Resuming asks again rather than reading the same reply.
                                child.branch(None).await?;
                                return Err(fail(message));
                            }
                        };
                        Ok(StepResult::Advance {
                            next,
                            child_session: Some(child.id().clone()),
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
    /// then merges their results (in branch order) via
    /// `join(&mut S, Vec<Result<B, String>>) -> Result<Next, String>`.
    ///
    /// Every branch runs to its end, and `join` decides what a failed one means: keep what the
    /// others found, or fail the node with
    /// `results.into_iter().collect::<Result<Vec<_>, _>>()?`.
    pub fn parallel<B, J>(
        mut self,
        id: impl Into<NodeId>,
        branches: Vec<Branch<S, B>>,
        join: J,
    ) -> Self
    where
        B: Send + 'static,
        J: Fn(&mut S, Vec<Result<B, String>>) -> Result<Next, String> + Send + Sync + 'static,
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
                                cx.run,
                                cx.transition,
                                cx.last_branch.clone(),
                                cx.on_child.clone(),
                            );
                            let run = b.run.clone();
                            let s = snapshot.clone();
                            async move { run(b_cx, s).await }
                        });
                        let outputs = join_all(futs).await;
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
