//! The runtime, sessions, turns and the session worker. The loop itself is in `turn`.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures_util::{FutureExt, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{OnceCell, broadcast, mpsc, oneshot};

use crate::agent::Agent;
use crate::compact::{CompactReport, Compactor};
use crate::context::{Live, SessionSnapshot};
use crate::env::{Env, no_env_arc};
use crate::error::{Error, Panicked};
use crate::event::Event;
use crate::hook::{self, HookEvent, InputKind};
use crate::hooks::{HookCx, Hooks, Ops, panicked};
use crate::provider::{Abort, Provider};
use crate::record::{
    Entry, Lineage, MemoryStore, Origin, RECORD_VERSION, Record, SessionId, Store, StoreError,
    new_id,
};
use crate::runner::{Runner, ToolRunner};
use crate::turn::{self, TurnInput, TurnJob};
use crate::types::{
    Effort, EffortChoice, ErrorKind, Message, ModelRequest, Response, Role, StreamEvent, ToolSpec,
    Usage,
};
use crate::watch::InFlight;

/// The final result of a completed turn.
#[derive(Clone, Debug)]
pub struct Reply {
    /// The turn's id, as in its events.
    pub turn: String,
    /// Text of the last assistant message.
    pub text: String,
    /// `None` when an [`Input`](crate::hook::Input) hook dropped the prompt.
    pub message: Option<Message>,
    /// Tokens used over the whole turn.
    pub usage: Usage,
}

impl std::fmt::Display for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// A turn paused cleanly: by a hook ([`HookCx::suspend`](crate::HookCx::suspend)) or a call
/// that ended [`ToolFailure::Suspended`](crate::ToolFailure::Suspended). Continue later with [`Session::resume`].
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
pub struct Suspended {
    /// The turn's id, as in its events.
    pub turn: String,
    /// What suspended it, in the hook's own terms.
    pub kind: String,
    /// What goes with it, such as a wait token or pending call id.
    pub data: Value,
    /// Tokens used over the turn before it suspended.
    pub usage: Usage,
}

/// The non-error result of a turn ([`Turn::wait`]).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum TurnOutcome {
    /// The turn finished with a reply.
    Replied(Reply),
    /// A hook suspended the turn cleanly; continue later with [`Session::resume`].
    Suspended(Suspended),
}

impl TurnOutcome {
    /// The reply, if the turn finished with one.
    pub fn reply(&self) -> Option<&Reply> {
        match self {
            Self::Replied(r) => Some(r),
            Self::Suspended(_) => None,
        }
    }

    /// Unwraps the reply, if the turn finished with one.
    pub fn into_reply(self) -> Option<Reply> {
        match self {
            Self::Replied(r) => Some(r),
            Self::Suspended(_) => None,
        }
    }

    /// The suspension details, if the turn was suspended.
    pub fn suspended(&self) -> Option<&Suspended> {
        match self {
            Self::Suspended(s) => Some(s),
            Self::Replied(_) => None,
        }
    }

    /// Unwraps the suspension details, if the turn was suspended.
    pub fn into_suspended(self) -> Option<Suspended> {
        match self {
            Self::Suspended(s) => Some(s),
            Self::Replied(_) => None,
        }
    }

    /// The turn's id, as in its events.
    pub fn turn(&self) -> &str {
        match self {
            Self::Replied(r) => &r.turn,
            Self::Suspended(s) => &s.turn,
        }
    }

    /// Tokens used over the turn.
    pub fn usage(&self) -> &Usage {
        match self {
            Self::Replied(r) => &r.usage,
            Self::Suspended(s) => &s.usage,
        }
    }
}

impl std::fmt::Display for TurnOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Replied(r) => r.fmt(f),
            Self::Suspended(s) => write!(f, "suspended: {}", s.kind),
        }
    }
}

/// Shared services for every session: provider, store, env, default model and app-wide hooks.
#[derive(Clone)]
pub struct Runtime {
    inner: Arc<RtInner>,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("model", &self.inner.model)
            .field("env", &self.inner.env.describe())
            .finish_non_exhaustive()
    }
}

pub(crate) struct RtInner {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) store: Arc<dyn Store>,
    model: Option<String>,
    hooks: Hooks,
    env: Arc<dyn Env>,
    runner: Option<Runner>,
    sessions: Mutex<HashMap<SessionId, LiveRef>>,
}

struct LiveRef {
    tx: mpsc::WeakUnboundedSender<Job>,
    shared: Weak<Shared>,
}

/// Builds a [`Runtime`]. Only a provider is needed; everything else has a default.
#[derive(Default)]
pub struct RuntimeBuilder {
    provider: Option<Arc<dyn Provider>>,
    store: Option<Arc<dyn Store>>,
    model: Option<String>,
    hooks: Hooks,
    env: Option<Arc<dyn Env>>,
    runner: Option<Runner>,
}

impl std::fmt::Debug for RuntimeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeBuilder")
            .field("model", &self.model)
            .field("hooks", &self.hooks)
            .finish_non_exhaustive()
    }
}

impl RuntimeBuilder {
    /// The model backend. An `Arc<dyn Provider>` works too.
    pub fn provider(mut self, provider: impl Provider + 'static) -> Self {
        self.provider = Some(Arc::new(provider));
        self
    }

    /// Defaults to a [`MemoryStore`]. An `Arc<dyn Store>` works too, to share one store.
    pub fn store(mut self, store: impl Store + 'static) -> Self {
        self.store = Some(Arc::new(store));
        self
    }

    /// The model used when an agent does not name one.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The environment tools act in, unless an agent sets its own or a session inherits its
    /// parent's.
    pub fn env(mut self, env: impl Env + 'static) -> Self {
        self.env = Some(Arc::new(env));
        self
    }

    /// How tool calls run ([`ToolRunner`]), unless an agent sets its own or a session inherits
    /// its parent's. Without one, the loop invokes each call's tool.
    pub fn runner(mut self, runner: impl ToolRunner) -> Self {
        self.runner = Some(Runner::new(runner));
        self
    }

    /// A hook for every session of this runtime, including sessions tools open. Runs before the
    /// agent's own hooks.
    pub fn on<E, F, Fut>(mut self, f: F) -> Self
    where
        E: HookEvent,
        F: Fn(E, HookCx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = E::Out> + Send + 'static,
    {
        self.hooks.add(f);
        self
    }

    /// A bundle of hooks for every session (see [`on`](Self::on)).
    pub fn hooks(mut self, hooks: Hooks) -> Self {
        self.hooks.extend(hooks);
        self
    }

    /// The runtime. Without a provider, every model call fails with a clear error.
    pub fn build(self) -> Runtime {
        Runtime {
            inner: Arc::new(RtInner {
                provider: self.provider.unwrap_or_else(|| Arc::new(NoProvider)),
                store: self.store.unwrap_or_else(|| Arc::new(MemoryStore::new())),
                model: self.model,
                hooks: self.hooks,
                env: self.env.unwrap_or_else(no_env_arc),
                runner: self.runner,
                sessions: Mutex::default(),
            }),
        }
    }
}

impl Runtime {
    pub(crate) fn inner(&self) -> &Arc<RtInner> {
        &self.inner
    }

    pub(crate) fn from_inner(inner: Arc<RtInner>) -> Self {
        Self { inner }
    }

    /// Starts building a runtime.
    pub fn builder() -> RuntimeBuilder {
        RuntimeBuilder::default()
    }

    /// Where sessions are kept.
    pub fn store(&self) -> &Arc<dyn Store> {
        &self.inner.store
    }

    /// The model backend.
    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.inner.provider
    }

    /// Opens a session. A new one is stored with its first record: until then, reading it
    /// leaves nothing in the store. Opening an id that is already live in this
    /// runtime returns that session, with the agent it was opened with. Must be called inside a
    /// tokio runtime.
    pub fn session(&self, agent: &Agent, id: SessionId) -> Session {
        open(&self.inner, agent, id, None, None)
    }
}

/// What a session started by another takes from it, unless its agent sets its own: where its
/// tools act and how its calls run.
#[derive(Clone)]
pub(crate) struct Inherit {
    pub(crate) env: Arc<dyn Env>,
    pub(crate) runner: Option<Runner>,
}

fn open(
    rt: &Arc<RtInner>,
    agent: &Agent,
    id: SessionId,
    lineage: Option<Lineage>,
    inherit: Option<Inherit>,
) -> Session {
    let mut sessions = rt.sessions.lock().unwrap();
    sessions.retain(|_, r| r.shared.strong_count() > 0);
    if let Some(r) = sessions.get(&id)
        && let (Some(tx), Some(shared)) = (r.tx.upgrade(), r.shared.upgrade())
    {
        return Session {
            tx,
            shared,
            link: None,
        };
    }
    start(&mut sessions, rt, agent, id, lineage, None, inherit)
}

fn start(
    sessions: &mut HashMap<SessionId, LiveRef>,
    rt: &Arc<RtInner>,
    agent: &Agent,
    id: SessionId,
    lineage: Option<Lineage>,
    fork: Option<Vec<Entry>>,
    inherit: Option<Inherit>,
) -> Session {
    let (env, runner) = match inherit {
        Some(i) => (i.env, i.runner),
        None => (rt.env.clone(), rt.runner.clone()),
    };
    let runner = agent.runner.clone().or(runner);
    let hooks = runner
        .as_ref()
        .map(|r| r.hooks.clone())
        .unwrap_or_default()
        .and(rt.hooks.clone())
        .and(agent.hooks.clone());
    let shared = Arc::new(Shared {
        env: agent.env.clone().unwrap_or(env),
        runner,
        status: Mutex::default(),
        leaf: Mutex::default(),
        id: id.clone(),
        rt: rt.clone(),
        agent: agent.clone(),
        hooks,
        events: broadcast::channel(512).0,
        watch: Mutex::default(),
        init: OnceCell::new(),
        initial: Mutex::new(None),
        queue: Mutex::default(),
        ops: Mutex::default(),
        stale: AtomicBool::new(false),
        new_lineage: lineage,
        fork: Mutex::new(fork.map(Arc::new)),
        lineage: OnceLock::new(),
        claimed: AtomicBool::new(false),
        header: Mutex::new(None),
    });
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(worker(shared.clone(), rx));
    sessions.insert(
        id,
        LiveRef {
            tx: tx.downgrade(),
            shared: Arc::downgrade(&shared),
        },
    );
    Session {
        tx,
        shared,
        link: None,
    }
}

/// Opens (or reopens, when `id` already exists in the store) a child session started from
/// `parent`. Its turns are aborted with `link`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_child(
    rt: &Arc<RtInner>,
    parent: &SessionId,
    parent_lineage: Option<Lineage>,
    agent: &Agent,
    id: SessionId,
    origin: Origin,
    turn: Option<String>,
    link: Option<Abort>,
    inherit: Inherit,
) -> Session {
    let (root, depth) = match parent_lineage {
        Some(l) => (l.root, l.depth + 1),
        None => (parent.clone(), 1),
    };
    let lineage = Lineage {
        parent: parent.clone(),
        root,
        depth,
        origin,
        turn,
    };
    let mut child = open(rt, agent, id, Some(lineage), Some(inherit));
    child.link = link;
    child
}

struct NoProvider;

impl Provider for NoProvider {
    fn stream(
        &self,
        _req: ModelRequest,
        _abort: Abort,
    ) -> futures_util::stream::BoxStream<'static, StreamEvent> {
        futures_util::stream::iter([StreamEvent::Done(Response::error(
            ErrorKind::Other,
            "no provider configured (RuntimeBuilder::provider)",
        ))])
        .boxed()
    }
}

/// A snapshot of a session for status lines.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[non_exhaustive]
pub struct SessionStatus {
    /// The model in use, after the session's own changes.
    pub model: Option<String>,
    /// The reasoning effort in use, if any is set.
    pub reasoning: Option<Effort>,
    /// The model the session itself last recorded ([`Session::set_model`]); `None` when it uses
    /// the agent's or the runtime's.
    pub session_model: Option<String>,
    /// The effort the session itself last chose ([`Session::set_reasoning`]); `None` when it
    /// uses the agent's.
    pub session_reasoning: Option<EffortChoice>,
    /// The session's label, if it has one.
    pub label: Option<String>,
    /// Input tokens of the current context, as the next request would send it: what the
    /// provider reported up to the last reply, and the agent's
    /// [estimator](crate::Agent::estimator)'s count of what came after (nothing without one).
    /// The same number
    /// [`Event::StepStarted`](crate::Event::StepStarted) gives.
    pub context_tokens: u64,
    /// The model's context window, when known.
    pub context_window: Option<u32>,
}

pub(crate) struct Shared {
    status: Mutex<SessionStatus>,
    /// The entry the next message follows, as last published; `None` until the session is first
    /// projected.
    leaf: Mutex<Option<Option<String>>>,
    pub(crate) id: SessionId,
    pub(crate) rt: Arc<RtInner>,
    pub(crate) agent: Agent,
    pub(crate) hooks: Hooks,
    /// Where its tools act: its agent's env, else its parent's, else the runtime's.
    env: Arc<dyn Env>,
    /// How its calls run, chosen as the env is.
    pub(crate) runner: Option<Runner>,
    pub(crate) events: broadcast::Sender<Event>,
    /// What the session has that isn't recorded, as of the last event sent: events are sent
    /// under this lock, so [`Session::watch`] takes it and subscribes in one breath.
    watch: Mutex<InFlight>,
    init: OnceCell<Result<(), StoreError>>,
    /// The entries loaded at init, and whether the session existed before.
    initial: Mutex<Option<(Live, bool)>>,
    /// Steers, under one lock with the running turn, so a steer is either taken by the turn
    /// or refused, never accepted and then lost.
    pub(crate) queue: Mutex<Queue>,
    pub(crate) ops: Mutex<Ops>,
    /// Set when an append failed: the store may hold part of the batch, so the context is
    /// projected from the store again before the next job.
    stale: AtomicBool,
    /// For a new child, what its header will say.
    new_lineage: Option<Lineage>,
    /// Initial log for a fork. Concurrent opens must wait for the same initialization.
    fork: Mutex<Option<Arc<Vec<Entry>>>>,
    /// Where the session comes from, as its header says; set once it is loaded.
    lineage: OnceLock<Option<Lineage>>,
    /// Whether the store granted this session's claim, to release when it closes.
    claimed: AtomicBool,
    /// A new session's header, held back until its first record: a session nothing was
    /// written to leaves nothing in the store.
    header: Mutex<Option<Entry>>,
}

/// Steers for the running turn.
#[derive(Default)]
pub(crate) struct Queue {
    /// The running turn's id.
    pub(crate) running: Option<String>,
    pub(crate) steer: Vec<Queued>,
}

/// A user message waiting for the running turn's next safe point.
pub(crate) struct Queued {
    /// The id [`Session::steer`] returned, which the input events carry.
    pub(crate) id: String,
    pub(crate) text: String,
    pub(crate) kind: InputKind,
}

/// A steer the running turn took: what [`Session::steer`] returns.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Steered {
    /// The steer's own id.
    pub input: String,
    /// The turn that took it.
    pub turn: String,
}

impl Shared {
    /// Where the session comes from; known once it is loaded.
    pub(crate) fn lineage(&self) -> Option<&Lineage> {
        self.lineage.get().and_then(Option::as_ref)
    }

    /// The top-level session this one descends from: itself when no other session started it.
    pub(crate) fn root(&self) -> &SessionId {
        self.lineage().map_or(&self.id, |l| &l.root)
    }

    /// Opens a new session started from this one, with its lineage. Its turns are aborted with
    /// `link`.
    pub(crate) fn child(
        &self,
        agent: &Agent,
        id: SessionId,
        origin: Origin,
        turn: Option<String>,
        link: Option<Abort>,
    ) -> Session {
        open_child(
            &self.rt,
            &self.id,
            self.lineage().cloned(),
            agent,
            id,
            origin,
            turn,
            link,
            self.inherit(),
        )
    }

    /// What a session started from this one inherits.
    pub(crate) fn inherit(&self) -> Inherit {
        Inherit {
            env: self.env.clone(),
            runner: self.runner.clone(),
        }
    }

    /// Records that an append failed: the store may hold part of it.
    /// Stores `entries`. A new session's first write claims it and puts its header first,
    /// returning `true` when that header was written.
    pub(crate) async fn store(&self, entries: &[Entry]) -> Result<bool, StoreError> {
        let store = &self.rt.store;
        let Some(header) = self.header.lock().unwrap().take() else {
            store.append(&self.id, entries).await?;
            return Ok(false);
        };
        let written = async {
            if !self.claimed.load(Ordering::SeqCst) {
                store.claim(&self.id).await?;
                self.claimed.store(true, Ordering::SeqCst);
            }
            if !store.load(&self.id).await?.is_empty() {
                return Err(StoreError::conflict(format!(
                    "session {} was started by another process",
                    self.id
                )));
            }
            let mut all = Vec::with_capacity(entries.len() + 1);
            all.push(header.clone());
            all.extend_from_slice(entries);
            store.append(&self.id, &all).await
        }
        .await;
        if written.is_err() && matches!(store.load(&self.id).await, Ok(e) if e.is_empty()) {
            // Nothing reached the store: the next write starts it.
            *self.header.lock().unwrap() = Some(header);
        }
        written.map(|()| true)
    }

    pub(crate) fn mark_stale(&self) {
        self.stale.store(true, Ordering::SeqCst);
    }

    /// After a failed append, the context as the store has it, projected as reopening the
    /// session would: where the last entry the store kept left it.
    async fn reconcile(&self, live: &mut Live) -> Result<(), StoreError> {
        if !self.stale.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        match self.rt.store.load(&self.id).await {
            Ok(entries) => {
                *live = Live::project(&entries);
                self.publish_status(live);
                Ok(())
            }
            Err(e) => {
                self.mark_stale();
                Err(e)
            }
        }
    }

    /// Loads the session once. One the store has is claimed now; a new one, and its header,
    /// wait for its first record ([`Shared::store`]).
    async fn init(&self) -> Result<(), Error> {
        let r = self
            .init
            .get_or_init(|| async {
                let store = &self.rt.store;
                let fork = self.fork.lock().unwrap().clone();
                let mut entries = if let Some(entries) = fork {
                    store.claim(&self.id).await?;
                    self.claimed.store(true, Ordering::SeqCst);
                    if !store.load(&self.id).await?.is_empty() {
                        return Err(StoreError::conflict(format!("session {} exists", self.id)));
                    }
                    if let Err(e) = store.append(&self.id, &entries).await {
                        let _ = store.delete(&self.id).await;
                        return Err(e);
                    }
                    self.fork.lock().unwrap().take();
                    Arc::unwrap_or_clone(entries)
                } else {
                    store.load(&self.id).await?
                };
                if !entries.is_empty() && !self.claimed.load(Ordering::SeqCst) {
                    store.claim(&self.id).await?;
                    self.claimed.store(true, Ordering::SeqCst);
                    // Read again under the claim: another process may have written meanwhile.
                    entries = store.load(&self.id).await?;
                }
                if let Some(Record::Header { v, .. }) = entries.first().map(|e| &e.record)
                    && *v > RECORD_VERSION
                {
                    return Err(StoreError::new(format!(
                        "session {} was written by a newer manifatura (record version {v}; this \
                         one reads up to {RECORD_VERSION})",
                        self.id
                    )));
                }
                let resumed = !entries.is_empty();
                let lineage = if resumed {
                    crate::record::lineage(&entries).cloned()
                } else {
                    *self.header.lock().unwrap() = Some(Entry::new(
                        None,
                        Record::Header {
                            v: RECORD_VERSION,
                            agent: self.agent.name.clone(),
                            lineage: self.new_lineage.clone(),
                        },
                    ));
                    self.new_lineage.clone()
                };
                let _ = self.lineage.set(lineage);
                // The status is known from the moment the session is read, before its first job.
                let live = Live::project(&entries);
                self.publish_status(&live);
                *self.initial.lock().unwrap() = Some((live, resumed));
                Ok(())
            })
            .await;
        r.clone().map_err(Error::Store)
    }

    pub(crate) fn env(&self) -> &Arc<dyn Env> {
        &self.env
    }

    pub(crate) fn status(&self) -> SessionStatus {
        self.status.lock().unwrap().clone()
    }

    pub(crate) fn model(&self, live: &Live) -> Option<String> {
        live.model
            .clone()
            .or_else(|| self.agent.model.clone())
            .or_else(|| self.rt.model.clone())
            .or_else(|| self.rt.provider.default_model())
    }

    /// The agent's estimator, if it has one.
    pub(crate) fn estimator(&self) -> Option<&dyn crate::Estimator> {
        self.agent.estimator.as_deref()
    }

    /// The estimator's count of a system prompt and its tools; 0 without one.
    pub(crate) fn prompt_tokens(&self, system: &str, tools: &[ToolSpec]) -> u64 {
        self.estimator().map_or(0, |e| e.prompt(system, tools))
    }

    pub(crate) fn window(&self, model: &str) -> Option<u32> {
        self.agent.context_window.or_else(|| {
            self.rt
                .provider
                .model_info(model)
                .and_then(|i| i.context_window)
        })
    }

    pub(crate) fn publish_status(&self, live: &Live) {
        *self.leaf.lock().unwrap() = Some(live.leaf.clone());
        let model = self.model(live);
        let mut s = self.status.lock().unwrap();
        s.context_window = model.as_deref().and_then(|m| self.window(m));
        s.model = model;
        s.reasoning = live.reasoning.map_or(self.agent.reasoning, Option::from);
        s.session_model = live.model.clone();
        s.session_reasoning = live.reasoning;
        s.label = live.label.clone();
        // The last request's prompt; before one, the agent's own, as a step would send it.
        let prompt = live.prompt.unwrap_or_else(|| {
            let specs: Vec<ToolSpec> = self
                .agent
                .tools
                .iter()
                .filter(|t| !t.is_deferred())
                .map(|t| t.spec().clone())
                .collect();
            self.prompt_tokens(&self.agent.instructions, &specs)
        });
        s.context_tokens = live.estimate(self.estimator(), prompt);
    }

    pub(crate) fn cx(
        self: &Arc<Self>,
        live: &Live,
        turn: Option<&str>,
        step: Option<usize>,
        abort: &Abort,
    ) -> HookCx {
        HookCx {
            shared: self.clone(),
            turn: turn.map(str::to_string),
            step,
            abort: abort.clone(),
            state: live.state.clone(),
            tools: Arc::from([]),
            leaf: live.leaf.clone(),
            last_message_entry: live.last_message_entry().map(str::to_string),
            last_branch: live.last_branch.clone(),
            entry_count: live.entry_count,
        }
    }

    /// Runs the `Event` hooks, then sends the event to subscribers.
    pub(crate) async fn emit(&self, cx: &HookCx, event: Event) {
        if self.hooks.has::<Event>() {
            self.hooks.run(event.clone(), cx).await;
        }
        self.send(event, None);
    }

    /// As [`emit`](Self::emit), for the event of something just recorded: the watched leaf
    /// moves to `leaf` as it is sent, not before, so a watcher never has an entry in its leaf
    /// and then its event.
    pub(crate) async fn emit_at(&self, cx: &HookCx, event: Event, leaf: Option<String>) {
        if self.hooks.has::<Event>() {
            self.hooks.run(event.clone(), cx).await;
        }
        self.send(event, Some(leaf));
    }

    /// Sends an event to subscribers only, following it in what [`Session::watch`] gives.
    pub(crate) fn send(&self, event: Event, leaf: Option<Option<String>>) {
        let mut w = self.watch.lock().unwrap();
        w.apply(&event);
        if let Some(leaf) = leaf {
            w.leaf = leaf;
        }
        let _ = self.events.send(event);
    }

    /// Tells watchers a queued input won't be placed.
    pub(crate) fn dropped(&self, turn: &str, id: &str) {
        self.send(
            Event::InputDropped {
                turn: turn.into(),
                id: id.into(),
            },
            None,
        );
    }

    /// Sets the watched leaf where no event is pending: as the session is first projected.
    pub(crate) fn set_watched_leaf(&self, leaf: Option<String>) {
        self.watch.lock().unwrap().leaf = leaf;
    }

    /// Tells watchers an input is waiting. Called under the queue's lock, so the input can't
    /// be placed before this is sent.
    pub(crate) fn queued(&self, turn: Option<&str>, q: &Queued) {
        self.send(
            Event::InputQueued {
                turn: turn.unwrap_or_default().into(),
                id: q.id.clone(),
                kind: q.kind,
                text: q.text.clone(),
            },
            None,
        );
    }
}

/// The context, read through the worker.
struct Snapshot {
    messages: Vec<Message>,
    state: BTreeMap<String, Value>,
    leaf: Option<String>,
    summary: SessionSnapshot,
}

/// Work for the session worker. Everything that touches the context runs here, in order.
enum Job {
    Turn(TurnJob),
    Compact {
        compactor: Arc<dyn Compactor>,
        focus: Option<String>,
        done: oneshot::Sender<Result<CompactReport, Error>>,
    },
    Branch {
        leaf: Option<String>,
        done: oneshot::Sender<Result<(), Error>>,
    },
    Fork {
        message_id: String,
        id: SessionId,
        done: oneshot::Sender<Result<Session, Error>>,
    },
    Record {
        record: Record,
        done: oneshot::Sender<Result<(), Error>>,
    },
    Snapshot {
        done: oneshot::Sender<Result<Snapshot, Error>>,
    },
}

/// A handle to one session. Cloning is cheap. When the last handle is dropped, the session
/// finishes its running and queued jobs, then stops and releases its claim on the store.
#[derive(Clone)]
pub struct Session {
    tx: mpsc::UnboundedSender<Job>,
    shared: Arc<Shared>,
    /// For a child: aborting this aborts the child's turns.
    link: Option<Abort>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.shared.id)
            .field("agent", &self.shared.agent.name)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// The session's id.
    pub fn id(&self) -> &SessionId {
        &self.shared.id
    }

    /// The agent the session was opened with.
    pub fn agent(&self) -> &Agent {
        &self.shared.agent
    }

    /// The runtime the session belongs to.
    pub fn runtime(&self) -> Runtime {
        Runtime::from_inner(self.shared.rt.clone())
    }

    /// Queues a turn for `input`. Turns of one session run in order.
    pub async fn prompt(&self, input: impl Into<String>) -> Result<Turn, Error> {
        self.shared.init().await?;
        let id = new_id();
        let input = input.into();
        let events = self.shared.events.subscribe();
        let abort = Abort::new();
        let (done, done_rx) = oneshot::channel();
        // Sent before the job, so the worker can't place it first.
        self.shared.queued(
            Some(&id),
            &Queued {
                id: id.clone(),
                text: input.clone(),
                kind: InputKind::Prompt,
            },
        );
        let sent = self.tx.send(Job::Turn(TurnJob {
            id: id.clone(),
            input: TurnInput::Prompt(input),
            abort: abort.clone(),
            link: self.link.clone(),
            done,
        }));
        if sent.is_err() {
            self.shared.dropped(&id, &id);
            return Err(Error::Closed(None));
        }
        Ok(Turn {
            id,
            done: done_rx,
            result: None,
            events,
            abort,
            finished: false,
        })
    }

    /// Continues a session without appending a new user message.
    ///
    /// - When unanswered tool calls sit at the end of the current branch, core runs
    ///   [`hook::UnfinishedCalls`](crate::hook::UnfinishedCalls) and then continues the loop.
    /// - When the current branch ends on a `User`, `Tool`, or `System` message (for example, after
    ///   a crash mid-stream or a pre-model suspension), core calls the model directly.
    /// - When the current branch already ends on a finished `Assistant` reply (or is empty),
    ///   returns that reply without calling the model.
    pub async fn resume(&self) -> Result<Turn, Error> {
        self.shared.init().await?;
        let id = new_id();
        let events = self.shared.events.subscribe();
        let abort = Abort::new();
        let (done, done_rx) = oneshot::channel();
        let sent = self.tx.send(Job::Turn(TurnJob {
            id: id.clone(),
            input: TurnInput::Resume,
            abort: abort.clone(),
            link: self.link.clone(),
            done,
        }));
        if sent.is_err() {
            return Err(Error::Closed(None));
        }
        Ok(Turn {
            id,
            done: done_rx,
            result: None,
            events,
            abort,
            finished: false,
        })
    }

    /// Adds a user message to the running turn at its next safe point: after the tool calls
    /// running now, before the next model call. A steer that arrives as the model writes its
    /// last reply keeps the turn going. `None` (and the text dropped) when no turn is running;
    /// use [`prompt`](Self::prompt) then.
    ///
    /// The session's [`Input`](crate::hook::Input) hooks run on it as it is placed, as
    /// [`InputKind::Steer`](crate::hook::InputKind::Steer).
    pub fn steer(&self, text: impl Into<String>) -> Option<Steered> {
        self.steer_into(None, text.into())
    }

    /// As [`steer`](Self::steer), but only into the turn `turn`: `None` when another turn, or
    /// none, is running. A client that steers what it saw running can't reach a later turn.
    pub fn steer_turn(&self, turn: &str, text: impl Into<String>) -> Option<Steered> {
        self.steer_into(Some(turn), text.into())
    }

    fn steer_into(&self, only: Option<&str>, text: String) -> Option<Steered> {
        let mut queue = self.shared.queue.lock().unwrap();
        let turn = queue.running.clone()?;
        if only.is_some_and(|t| t != turn) {
            return None;
        }
        let input = new_id();
        let q = Queued {
            id: input.clone(),
            text,
            kind: InputKind::Steer,
        };
        self.shared.queued(Some(&turn), &q);
        queue.steer.push(q);
        Some(Steered { input, turn })
    }

    /// Summarises older context with `compactor` (after any queued turns), optionally focused
    /// on a topic. Runs the [`BeforeCompact`](crate::hook::BeforeCompact) and
    /// [`Compacted`](crate::hook::Compacted) hooks.
    pub async fn compact(
        &self,
        compactor: Arc<dyn Compactor>,
        focus: Option<String>,
    ) -> Result<CompactReport, Error> {
        self.shared.init().await?;
        let (done, rx) = oneshot::channel();
        self.tx
            .send(Job::Compact {
                compactor,
                focus,
                done,
            })
            .map_err(|_| Error::Closed(None))?;
        rx.await.unwrap_or(Err(Error::Closed(None)))
    }

    /// Continues from an earlier tree entry: the next message becomes its child, starting a
    /// branch. `None` starts over from an empty context in the same session file. The choice is
    /// recorded ([`Record::Branch`]), so the session reopens where it left off.
    pub async fn branch(&self, entry: Option<String>) -> Result<(), Error> {
        self.shared.init().await?;
        let (done, rx) = oneshot::channel();
        self.tx
            .send(Job::Branch { leaf: entry, done })
            .map_err(|_| Error::Closed(None))?;
        rx.await.unwrap_or(Err(Error::Closed(None)))
    }

    /// Starts an independent session just before the user message with entry id `message_id`.
    /// The fork keeps the same agent and current model settings, but not the label or lineage.
    /// It copies only the message's ancestors, even on a different branch. Neither session
    /// sends a prompt. `id` must be unused, both in this runtime and in the store.
    ///
    /// ```no_run
    /// # use manifatura_core::{Session, SessionId, Error};
    /// # async fn example(session: &Session, message_id: String, id: SessionId) -> Result<(), Error> {
    /// let fork = session.fork(message_id, id).await?;
    /// fork.prompt("Try a different approach").await?.wait().await?;
    /// # Ok(()) }
    /// ```
    pub async fn fork(&self, message_id: String, id: SessionId) -> Result<Session, Error> {
        self.shared.init().await?;
        let (done, rx) = oneshot::channel();
        self.tx
            .send(Job::Fork {
                message_id,
                id,
                done,
            })
            .map_err(|_| Error::Closed(None))?;
        rx.await.unwrap_or(Err(Error::Closed(None)))
    }

    /// Opens (or reopens, when `id` already exists in the store) a child session started from this
    /// one by the app, running `agent`: a child whose header records its [`Lineage`] (this
    /// session, its root, its depth). Reopening an existing child preserves its stored lineage and
    /// history. Pass `SessionId::new()` for a fresh random id, or a deterministic id to reattach
    /// across restarts. A tool or a hook starts one with [`ToolCx::child`](crate::ToolCx::child)
    /// or [`HookCx::child`](crate::HookCx::child).
    ///
    /// ```no_run
    /// # async fn demo(session: manifatura_core::Session) -> Result<(), manifatura_core::Error> {
    /// use manifatura_core::{Agent, SessionId};
    ///
    /// let explore = Agent::new("Answer one question about the code.").name("explore");
    /// let child = session.child(&explore, SessionId::new()).await?;
    /// let outcome = child.prompt("Where is the tree projected?").await?.wait().await?;
    /// # Ok(()) }
    /// ```
    pub async fn child(&self, agent: &Agent, id: SessionId) -> Result<Session, Error> {
        self.shared.init().await?;
        Ok(self.shared.child(agent, id, Origin::App, None, None))
    }

    /// Where this session comes from, when another session started it.
    pub async fn lineage(&self) -> Result<Option<Lineage>, Error> {
        self.shared.init().await?;
        Ok(self.shared.lineage().cloned())
    }

    /// Uses `model` for this session from the next model call on, and records the choice.
    pub async fn set_model(&self, model: impl Into<String>) -> Result<(), Error> {
        self.record(Record::ModelChange {
            model: Some(model.into()),
            reasoning: None,
        })
        .await
    }

    /// Records the reasoning effort for the session's next model calls, over the agent's.
    /// [`EffortChoice::Default`] sends no effort, so the model reasons at its default.
    pub async fn set_reasoning(&self, choice: EffortChoice) -> Result<(), Error> {
        self.record(Record::ModelChange {
            model: None,
            reasoning: Some(choice),
        })
        .await
    }

    /// Names the session.
    pub async fn set_label(&self, name: impl Into<String>) -> Result<(), Error> {
        self.record(Record::Label { name: name.into() }).await
    }

    /// Writes session state between turns (`null` removes the key). Queued behind running work.
    pub async fn set_state(
        &self,
        key: impl Into<String>,
        value: impl serde::Serialize,
    ) -> Result<(), Error> {
        let value = serde_json::to_value(value).map_err(StoreError::from)?;
        self.record(Record::State {
            key: key.into(),
            value,
        })
        .await
    }

    /// Adds a note to the context: the model sees it with its next request, after any running
    /// turn. Unlike [`prompt`](Self::prompt), it starts no turn.
    pub async fn note(&self, text: impl Into<String>) -> Result<(), Error> {
        self.record(Record::Message {
            message: Message::system_note(text),
        })
        .await
    }

    /// Records custom data in the session tree. It never enters the context.
    pub async fn append_custom(
        &self,
        kind: impl Into<String>,
        data: impl serde::Serialize,
    ) -> Result<(), Error> {
        let data = serde_json::to_value(data).map_err(StoreError::from)?;
        self.record(Record::Custom {
            kind: kind.into(),
            data,
        })
        .await
    }

    async fn record(&self, record: Record) -> Result<(), Error> {
        self.shared.init().await?;
        let (done, rx) = oneshot::channel();
        self.tx
            .send(Job::Record { record, done })
            .map_err(|_| Error::Closed(None))?;
        rx.await.unwrap_or(Err(Error::Closed(None)))
    }

    /// Whether a turn is running now. Reads of the context ([`history`](Self::history),
    /// [`state`](Self::state)) wait for it to finish.
    pub fn is_running(&self) -> bool {
        self.shared.queue.lock().unwrap().running.is_some()
    }

    /// Model, context use and label, as of the last change. Empty until the session is first
    /// read, as its first prompt, query or [`lineage`](Self::lineage) does.
    pub fn status(&self) -> SessionStatus {
        self.shared.status()
    }

    /// Every record in the session file.
    pub async fn entries(&self) -> Result<Vec<Entry>, Error> {
        Ok(self.shared.rt.store.load(&self.shared.id).await?)
    }

    /// The current branch: the tree entries from the first to the one the next message follows,
    /// without meta records. After [`branch`](Self::branch), the branch it moved to.
    pub async fn path(&self) -> Result<Vec<Entry>, Error> {
        let leaf = self.snapshot().await?.leaf;
        let entries = self.entries().await?;
        Ok(crate::context::path_to(&entries, leaf.as_deref())
            .into_iter()
            .cloned()
            .collect())
    }

    /// Every event of every turn in this session.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.shared.events.subscribe()
    }

    /// What the session has that isn't recorded yet, and its events from that moment, taken
    /// together: no event falls between the two, and none is in both. The records up to
    /// [`InFlight::leaf`] are in the store ([`path`](Self::path) reads them, and may read
    /// further: the events of entries it read name them, to skip). A client that falls behind
    /// the events calls this again.
    pub fn watch(&self) -> (InFlight, broadcast::Receiver<Event>) {
        let w = self.shared.watch.lock().unwrap();
        let events = self.shared.events.subscribe();
        let mut in_flight = w.clone();
        in_flight.status = self.shared.status();
        (in_flight, events)
    }

    /// The current branch's messages as recorded so far, without waiting for queued work or a
    /// turn in progress: for showing a session while it runs (its latest message may still be
    /// streaming, and [`subscribe`](Self::subscribe) follows it from here).
    pub async fn history_so_far(&self) -> Result<Vec<Message>, Error> {
        let entries = self.entries().await?;
        let leaf = self.shared.leaf.lock().unwrap().clone();
        let live = match leaf {
            Some(leaf) => Live::project_at(&entries, leaf.as_deref()),
            None => Live::project(&entries),
        };
        // A call still running has no result recorded: the projection's stand-in for one is left out.
        Ok(live
            .messages
            .into_iter()
            .zip(live.ids)
            .filter(|(_, id)| !id.is_empty())
            .map(|(message, _)| message)
            .collect())
    }

    /// The current context, as the model would see it (after any queued work).
    pub async fn history(&self) -> Result<Vec<Message>, Error> {
        Ok(self.snapshot().await?.messages)
    }

    /// Reads a state key (after any queued work). `None` when it is unset or not a `T`.
    pub async fn state<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, Error> {
        Ok(self
            .snapshot()
            .await?
            .state
            .get(key)
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value(v.clone()).ok()))
    }

    /// Every state key and its value (after any queued work).
    pub async fn state_map(&self) -> Result<BTreeMap<String, Value>, Error> {
        Ok(self.snapshot().await?.state)
    }

    /// A read-only summary of the current branch (after any queued work): leaf, latest message
    /// role and entry id, unanswered tool calls, latest branch entry, and total entry count.
    pub async fn inspect(&self) -> Result<SessionSnapshot, Error> {
        Ok(self.snapshot().await?.summary)
    }

    async fn snapshot(&self) -> Result<Snapshot, Error> {
        self.shared.init().await?;
        let (done, rx) = oneshot::channel();
        self.tx
            .send(Job::Snapshot { done })
            .map_err(|_| Error::Closed(None))?;
        rx.await.unwrap_or(Err(Error::Closed(None)))
    }
}

/// One queued or running turn.
pub struct Turn {
    id: String,
    done: oneshot::Receiver<Result<TurnOutcome, Error>>,
    /// The result, once `done` resolved while reading events.
    result: Option<Result<TurnOutcome, Error>>,
    events: broadcast::Receiver<Event>,
    abort: Abort,
    finished: bool,
}

impl std::fmt::Debug for Turn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Turn")
            .field("id", &self.id)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl Turn {
    /// The turn's id, as in its events.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Aborts the turn. The running model call and tools are told; the turn ends as aborted.
    pub fn abort(&self) {
        self.abort.abort();
    }

    /// A handle that aborts this turn from elsewhere, such as a key handler.
    pub fn abort_handle(&self) -> Abort {
        self.abort.clone()
    }

    /// The next event of this turn; `None` after `turn.completed`.
    pub async fn next_event(&mut self) -> Option<Event> {
        if self.finished {
            return None;
        }
        loop {
            let received = if self.result.is_some() {
                // Finished: only events already buffered remain.
                match self.events.try_recv() {
                    Ok(e) => Ok(e),
                    Err(broadcast::error::TryRecvError::Lagged(n)) => {
                        Err(broadcast::error::RecvError::Lagged(n))
                    }
                    Err(_) => Err(broadcast::error::RecvError::Closed),
                }
            } else {
                tokio::select! {
                    biased;
                    e = self.events.recv() => e,
                    r = &mut self.done => {
                        // The worker finished (or died) without us seeing turn.completed yet.
                        self.result = Some(r.unwrap_or(Err(Error::Closed(None))));
                        continue;
                    }
                }
            };
            match received {
                Ok(e) if e.turn() == self.id => {
                    self.finished = matches!(e, Event::TurnCompleted { .. });
                    return Some(e);
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    self.finished = true;
                    return None;
                }
            }
        }
    }

    /// Waits for the turn to finish or suspend. Failed and aborted turns are errors.
    pub async fn wait(self) -> Result<TurnOutcome, Error> {
        match self.result {
            Some(r) => r,
            None => self.done.await.unwrap_or(Err(Error::Closed(None))),
        }
    }
}

async fn worker(shared: Arc<Shared>, mut rx: mpsc::UnboundedReceiver<Job>) {
    let mut live: Option<Live> = None;
    // Set when something panicked outside a turn: the session is closed, and every job after
    // fails with what panicked.
    let mut closed: Option<Panicked> = None;
    while let Some(job) = rx.recv().await {
        if let Some(why) = &closed {
            job.fail(&shared, Error::Closed(Some(why.clone())));
            continue;
        }
        if let Err(e) = shared.init().await {
            job.fail(&shared, e);
            continue;
        }
        if live.is_none() {
            let (mut l, resumed) = shared
                .initial
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| (Live::project(&[]), false));
            shared.publish_status(&l);
            shared.set_watched_leaf(l.leaf.clone());
            let abort = Abort::new();
            let cx = shared.cx(&l, None, None, &abort);
            let started = AssertUnwindSafe(async {
                shared.hooks.run(hook::SessionStart { resumed }, &cx).await;
                // A failure here surfaces with the job's own store access.
                let _ = turn::flush(&shared, &mut l, None, &abort).await;
            })
            .catch_unwind()
            .await;
            if let Err(payload) = started {
                let why = panicked(payload.as_ref());
                job.fail(&shared, Error::Closed(Some(why.clone())));
                shared.send(
                    Event::SessionClosed {
                        reason: why.clone(),
                    },
                    None,
                );
                closed = Some(why);
                continue;
            }
            live = Some(l);
        }
        let live = live.as_mut().unwrap();
        if let Err(e) = shared.reconcile(live).await {
            job.fail(&shared, e.into());
            continue;
        }
        match job {
            Job::Turn(job) => {
                shared.queue.lock().unwrap().running = Some(job.id.clone());
                // A child's turn is aborted with what started it.
                let linked = job.link.clone().map(|link| {
                    let abort = job.abort.clone();
                    tokio::spawn(async move {
                        link.aborted().await;
                        abort.abort();
                    })
                });
                let result = match AssertUnwindSafe(turn::run(&shared, live, &job))
                    .catch_unwind()
                    .await
                {
                    Ok(r) => r,
                    // The loop itself panicked: its turn still ends for watchers, with no hooks,
                    // which may be what panicked.
                    Err(payload) => {
                        let e = Error::Panicked(panicked(payload.as_ref()));
                        turn::drop_queued(&shared, &job.id);
                        shared.send(
                            Event::TurnCompleted {
                                turn: job.id.clone(),
                                result: Err(e.clone()),
                                usage: Default::default(),
                            },
                            None,
                        );
                        Err(e)
                    }
                };
                if let Some(linked) = linked {
                    linked.abort();
                }
                // Steers a hook queued as the turn ended, outside it.
                turn::drop_queued(&shared, "");
                let _ = job.done.send(result);
            }
            Job::Compact {
                compactor,
                focus,
                done,
            } => {
                let abort = Abort::new();
                let compacted = AssertUnwindSafe(async {
                    let mut r = turn::compact(&shared, live, compactor, focus, None, &abort).await;
                    if let Err(e) = turn::flush(&shared, live, None, &abort).await
                        && r.is_ok()
                    {
                        r = Err(e);
                    }
                    r
                })
                .catch_unwind()
                .await;
                match compacted {
                    Ok(r) => {
                        let _ = done.send(r);
                    }
                    Err(payload) => {
                        let why = panicked(payload.as_ref());
                        let _ = done.send(Err(Error::Closed(Some(why.clone()))));
                        shared.send(
                            Event::SessionClosed {
                                reason: why.clone(),
                            },
                            None,
                        );
                        closed = Some(why);
                    }
                }
            }
            Job::Branch { leaf, done } => {
                let _ = done.send(branch(&shared, live, leaf).await);
            }
            Job::Fork {
                message_id,
                id,
                done,
            } => {
                let _ = done.send(fork(&shared, message_id, id).await);
            }
            Job::Snapshot { done } => {
                let _ = done.send(Ok(Snapshot {
                    messages: live.messages.clone(),
                    state: (*live.state).clone(),
                    leaf: live.leaf.clone(),
                    summary: live.snapshot(),
                }));
            }
            Job::Record { record, done } => {
                let _ = done.send(record_one(&shared, live, record).await);
            }
        }
    }
    // Every handle is gone: the session is closed.
    if shared.claimed.swap(false, Ordering::SeqCst) {
        shared.rt.store.release(&shared.id).await;
    }
}

/// Records what the app asked for between turns, and tells watchers.
async fn record_one(shared: &Arc<Shared>, live: &mut Live, record: Record) -> Result<(), Error> {
    let ids = turn::append(shared, live, vec![record.clone()]).await?;
    let entry = ids.into_iter().next().unwrap_or_default();
    let cx = shared.cx(live, None, None, &Abort::new());
    let leaf = live.leaf.clone();
    match record {
        Record::Message { message } => {
            let event = Event::MessageAppended {
                turn: String::new(),
                entry,
                message,
                call: None,
            };
            shared.emit_at(&cx, event, leaf).await;
        }
        Record::Custom { kind, data } => {
            let event = Event::Custom {
                turn: String::new(),
                entry,
                call_id: None,
                kind,
                data,
            };
            shared.emit_at(&cx, event, leaf).await;
        }
        Record::Label { .. } | Record::ModelChange { .. } => {
            let status = shared.status();
            shared.emit(&cx, Event::StatusChanged { status }).await;
        }
        _ => {}
    }
    Ok(())
}

async fn fork(shared: &Shared, message_id: String, id: SessionId) -> Result<Session, Error> {
    let rt = &shared.rt;
    let entries = rt.store.load(&shared.id).await?;
    let Some(target) = entries.iter().find(|e| e.id == message_id) else {
        return Err(Error::NoEntry(message_id));
    };
    if !matches!(&target.record, Record::Message { message } if message.role == Role::User) {
        return Err(Error::NotUserMessage(message_id));
    }
    let path = crate::context::path_to(&entries, target.parent_id.as_deref());
    let mut ancestors = path.into_iter().peekable();
    let header = Entry::new(
        None,
        Record::Header {
            v: RECORD_VERSION,
            agent: shared.agent.name.clone(),
            lineage: None,
        },
    );
    let old_header = entries.first().map(|e| &e.id);
    let mut log = vec![header];
    // Keep model changes in log order so effort changes stay next to the same messages.
    for e in &entries {
        if ancestors.next_if(|a| a.id == e.id).is_some() {
            if !matches!(e.record, Record::Header { .. }) {
                let mut copy = e.clone();
                if copy.parent_id.as_ref() == old_header {
                    copy.parent_id = Some(log[0].id.clone());
                }
                log.push(copy);
            }
        } else if matches!(e.record, Record::ModelChange { .. }) {
            log.push(e.clone());
        }
    }
    let session = {
        let mut sessions = rt.sessions.lock().unwrap();
        sessions.retain(|_, r| r.shared.strong_count() > 0);
        if sessions.contains_key(&id) {
            return Err(StoreError::conflict(format!("session {id} exists")).into());
        }
        start(
            &mut sessions,
            rt,
            &shared.agent,
            id,
            None,
            Some(log),
            Some(shared.inherit()),
        )
    };
    session.shared.init().await?;
    Ok(session)
}

/// Moves the session to `leaf`, recorded so that reopening it goes on from there too.
async fn branch(shared: &Arc<Shared>, live: &mut Live, leaf: Option<String>) -> Result<(), Error> {
    let mut entries = shared.rt.store.load(&shared.id).await?;
    let known = leaf
        .as_deref()
        .is_none_or(|l| entries.iter().any(|e| e.id == l && !e.record.is_meta()));
    if !known {
        return Err(Error::NoEntry(leaf.unwrap_or_default()));
    }
    let e = Entry::new(None, Record::Branch { leaf: leaf.clone() });
    let wrote_header = match shared.store(std::slice::from_ref(&e)).await {
        Ok(wrote) => wrote,
        Err(err) => {
            shared.mark_stale();
            return Err(err.into());
        }
    };
    entries.push(e);
    *live = Live::project_at(&entries, leaf.as_deref());
    if wrote_header {
        live.entry_count += 1;
    }
    shared.publish_status(live);
    let cx = shared.cx(live, None, None, &Abort::new());
    let leaf = live.leaf.clone();
    let event = Event::BranchChanged { leaf: leaf.clone() };
    shared.emit_at(&cx, event, leaf).await;
    Ok(())
}

impl Job {
    fn fail(self, shared: &Shared, e: Error) {
        match self {
            Job::Turn(j) => {
                if matches!(j.input, TurnInput::Prompt(_)) {
                    shared.dropped(&j.id, &j.id);
                }
                let _ = j.done.send(Err(e));
            }
            Job::Compact { done, .. } => {
                let _ = done.send(Err(e));
            }
            Job::Branch { done, .. } | Job::Record { done, .. } => {
                let _ = done.send(Err(e));
            }
            Job::Fork { done, .. } => {
                let _ = done.send(Err(e));
            }
            Job::Snapshot { done } => {
                let _ = done.send(Err(e));
            }
        }
    }
}
