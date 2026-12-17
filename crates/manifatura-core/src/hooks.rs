//! The hook registry and the context every hook gets.

use std::any::{Any, TypeId};
use std::collections::BTreeMap;
use std::future::Future;
use std::ops::ControlFlow;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::agent::Agent;
use crate::compact::Compactor;
use crate::env::Env;
use crate::error::{Error, Panicked, Stopped};
use crate::hook::HookEvent;
use crate::hook::InputKind;
use crate::provider::Abort;
use crate::record::{Entry, Lineage, Origin, SessionId, new_id};
use crate::runtime::{Queued, Session, SessionStatus, Shared};
use crate::tool::Tool;

type HookFn<E> = Arc<dyn Fn(E, HookCx) -> BoxFuture<'static, <E as HookEvent>::Out> + Send + Sync>;

/// An ordered set of hooks, of any event types. Cheap to clone; a bundle of behaviour is a
/// function returning `Hooks`.
///
/// ```
/// use manifatura_core::{Hooks, hook};
///
/// fn no_shell() -> Hooks {
///     Hooks::new().on(|e: hook::ToolCall, _cx| async move {
///         match e.call.name.as_str() {
///             "exec_command" => hook::ToolDecision::Deny("no shell here".into()),
///             _ => hook::ToolDecision::Run(e),
///         }
///     })
/// }
/// ```
#[derive(Clone, Default)]
pub struct Hooks(Vec<(TypeId, Arc<dyn Any + Send + Sync>)>);

impl Hooks {
    /// No hooks.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a hook for the event type `E` (see [`hook`](crate::hook)).
    pub fn on<E, F, Fut>(mut self, f: F) -> Self
    where
        E: HookEvent,
        F: Fn(E, HookCx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = E::Out> + Send + 'static,
    {
        self.add(f);
        self
    }

    /// [`on`](Self::on), in place.
    pub fn add<E, F, Fut>(&mut self, f: F) -> &mut Self
    where
        E: HookEvent,
        F: Fn(E, HookCx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = E::Out> + Send + 'static,
    {
        let f: HookFn<E> = Arc::new(move |e, cx| Box::pin(f(e, cx)));
        self.0.push((TypeId::of::<E>(), Arc::new(f)));
        self
    }

    /// Appends `other`'s hooks after these.
    pub fn and(mut self, other: Hooks) -> Self {
        self.extend(other);
        self
    }

    /// Appends `other`'s hooks after these, in place.
    pub fn extend(&mut self, other: Hooks) {
        self.0.extend(other.0);
    }

    /// Whether no hook is registered.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether any hook for `E` is registered.
    pub fn has<E: HookEvent>(&self) -> bool {
        self.0.iter().any(|(t, _)| *t == TypeId::of::<E>())
    }

    /// Runs the hooks for `E` in order, following the event's composition rule.
    pub(crate) async fn run<E: HookEvent>(&self, mut e: E, cx: &HookCx) -> E::Out {
        let mut hooks = Vec::new();
        for (t, f) in &self.0 {
            if *t == TypeId::of::<E>()
                && let Some(f) = f.downcast_ref::<HookFn<E>>()
            {
                hooks.push(f.clone());
            }
        }
        let last = hooks.len().saturating_sub(1);
        for (i, f) in hooks.into_iter().enumerate() {
            // The last hook's answer is final: no copy is needed for a next one.
            let kept = if i < last { e.keep() } else { None };
            let out = match AssertUnwindSafe(f(e, cx.clone())).catch_unwind().await {
                Ok(out) => out,
                Err(payload) => {
                    std::panic::resume_unwind(Box::new(hook_panicked::<E>(payload.as_ref())))
                }
            };
            match E::next(out, kept) {
                ControlFlow::Continue(next) => e = next,
                ControlFlow::Break(out) => return out,
            }
        }
        e.finish()
    }
}

/// A hook for `E` panicked with `payload`: carried on as the panic's payload, so whoever
/// catches it can say which hook.
fn hook_panicked<E>(payload: &(dyn Any + Send)) -> Panicked {
    // `manifatura_core::hook::ToolResult` → `ToolResult`; generics keep their own path.
    let full = std::any::type_name::<E>();
    let (head, tail) = full.split_at(full.find('<').unwrap_or(full.len()));
    Panicked {
        hook: Some(format!(
            "{}{tail}",
            head.rsplit("::").next().unwrap_or(head)
        )),
        message: panic_message(payload),
    }
}

/// What panicked: a hook's panic as it was carried, or other code's with its message.
pub(crate) fn panicked(payload: &(dyn Any + Send)) -> Panicked {
    match payload.downcast_ref::<Panicked>() {
        Some(p) => p.clone(),
        None => Panicked {
            hook: None,
            message: panic_message(payload),
        },
    }
}

/// Why something panicked, in words: the payload's message, or a hook's panic as a line.
pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(p) = payload.downcast_ref::<Panicked>() {
        p.to_string()
    } else if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "no message".into()
    }
}

impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Hooks").field(&self.0.len()).finish()
    }
}

/// Changes hooks asked for, applied by the loop at its next safe point: before each model call
/// (once before the `Step` hooks and once after them), when the turn ends, and after hooks
/// that run outside turns; never between a tool call and its result.
#[derive(Default)]
pub(crate) struct Ops {
    pub writes: Vec<(String, Value)>,
    pub custom: Vec<(String, Value)>,
    pub notes: Vec<String>,
    pub compact: Option<(Arc<dyn Compactor>, Option<String>)>,
    pub stop: Option<Stopped>,
    pub suspend: Option<(String, Value)>,
}

/// What a hook can see and do.
#[derive(Clone)]
pub struct HookCx {
    pub(crate) shared: Arc<Shared>,
    pub(crate) turn: Option<String>,
    pub(crate) step: Option<usize>,
    pub(crate) abort: Abort,
    pub(crate) state: Arc<BTreeMap<String, Value>>,
    pub(crate) tools: Arc<[Tool]>,
    pub(crate) leaf: Option<String>,
    pub(crate) last_message_entry: Option<String>,
    pub(crate) last_branch: Option<String>,
    pub(crate) entry_count: usize,
}

impl std::fmt::Debug for HookCx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookCx")
            .field("session", &self.shared.id)
            .field("turn", &self.turn)
            .field("step", &self.step)
            .finish_non_exhaustive()
    }
}

impl HookCx {
    /// Runs the hooks for `event` in this session, the session's and its agent's, and gives
    /// their answer. For events the loop does not run itself, such as
    /// [`hook::Authorize`](crate::hook::Authorize) or one an app defines.
    pub async fn run<E: HookEvent>(&self, event: E) -> E::Out {
        self.shared.hooks.run(event, self).await
    }

    /// Asks the session's hooks whether `what` may happen ([`hook::Authorize`]).
    ///
    /// [`hook::Authorize`]: crate::hook::Authorize
    pub async fn authorize<T: Clone + Send + 'static>(
        &self,
        what: T,
    ) -> crate::hook::Authorization {
        self.run(crate::hook::Authorize(what)).await
    }

    /// The session the hook runs in.
    pub fn session_id(&self) -> &SessionId {
        &self.shared.id
    }

    /// The name of the agent the session runs ([`Agent::name`](crate::Agent::name)).
    pub fn agent_name(&self) -> &str {
        self.shared.agent.agent_name()
    }

    /// The agent the session runs, e.g. for a hook that starts a child like it.
    pub fn agent(&self) -> &Agent {
        &self.shared.agent
    }

    /// Opens a new session started by this hook, running `agent`: a child, as
    /// [`Session::child`](crate::Session::child) describes, whose lineage names the running
    /// turn. Its turns are aborted when that turn is.
    ///
    /// The session waits for what the hook awaits: a child prompted here holds the turn at this
    /// point until it replies, so start it without waiting (`tokio::spawn`) where the turn
    /// should go on. The child is stored like any session, and its events go to its own
    /// subscribers. A child runs its agent's hooks: a hook that starts children from an agent
    /// that has the same hook should stop at some depth ([`lineage`](Self::lineage)).
    pub fn child(&self, agent: &Agent) -> Session {
        self.shared.child(
            agent,
            Origin::Hook,
            self.turn.clone(),
            Some(self.abort.clone()),
        )
    }

    /// Opens (or reopens, when `id` already exists in the store) a child session with an explicit
    /// [`SessionId`], started by this hook and running `agent`. Its turns are aborted when this
    /// turn is.
    pub fn child_with_id(&self, agent: &Agent, id: SessionId) -> Session {
        self.shared.child_with_id(
            agent,
            id,
            Origin::Hook,
            self.turn.clone(),
            Some(self.abort.clone()),
        )
    }

    /// Where the session comes from, when another session started it.
    pub fn lineage(&self) -> Option<&Lineage> {
        self.shared.lineage()
    }

    /// The top-level session this one descends from: itself when no other session started it.
    /// For what applies to a whole tree of sessions, such as answers shared between them.
    pub fn root(&self) -> &SessionId {
        self.shared.root()
    }

    /// The running turn, if any.
    pub fn turn_id(&self) -> Option<&str> {
        self.turn.as_deref()
    }

    /// The 1-based model call within the turn, from the first `Step` on.
    pub fn step(&self) -> Option<usize> {
        self.step
    }

    /// The entry id the next tree record will follow, without reading the store. `None` on an
    /// empty branch.
    pub fn leaf(&self) -> Option<&str> {
        self.leaf.as_deref()
    }

    /// The entry id of the latest message on the current branch, without reading the store.
    /// During `ToolCall`, `ToolResult`, and `UnfinishedCalls`, this is the assistant message entry
    /// id that owns the tool batch, even if custom or state records were appended after it.
    pub fn last_message_entry(&self) -> Option<&str> {
        self.last_message_entry.as_deref()
    }

    /// The entry id of the most recent [`Record::Branch`](crate::Record::Branch), without reading
    /// the store.
    pub fn last_branch(&self) -> Option<&str> {
        self.last_branch.as_deref()
    }

    /// Total number of entries stored in this session log, without reading the store.
    pub fn entry_count(&self) -> usize {
        self.entry_count
    }

    /// The tools of this step, as the `Step` hooks left them (deferred ones included). Empty
    /// before the `Step` hooks have run and outside turns.
    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }

    /// One of [`tools`](Self::tools), by name.
    pub fn tool(&self, name: &str) -> Option<&Tool> {
        self.tools.iter().find(|t| t.name() == name)
    }

    /// The turn's abort signal (a fresh one outside turns).
    pub fn abort(&self) -> &Abort {
        &self.abort
    }

    /// The environment the agent's tools act in.
    pub fn env(&self) -> &Arc<dyn Env> {
        self.shared.env()
    }

    /// Model, reasoning, label and context use, as of the last change.
    pub fn status(&self) -> SessionStatus {
        self.shared.status()
    }

    /// Session state, including writes hooks made that are not applied yet.
    pub fn state<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let pending = self
            .shared
            .ops
            .lock()
            .unwrap()
            .writes
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone());
        let v = match pending {
            Some(v) => v,
            None => self.state.get(key)?.clone(),
        };
        if v.is_null() {
            return None;
        }
        serde_json::from_value(v).ok()
    }

    /// Every state key and its value, including writes not applied yet.
    pub fn state_map(&self) -> BTreeMap<String, Value> {
        let mut map = (*self.state).clone();
        for (k, v) in &self.shared.ops.lock().unwrap().writes {
            if v.is_null() {
                map.remove(k);
            } else {
                map.insert(k.clone(), v.clone());
            }
        }
        map
    }

    /// Writes session state (`null` removes the key).
    ///
    /// # Panics
    ///
    /// Panics if `value` fails to serialize to JSON.
    pub fn set_state(&self, key: impl Into<String>, value: impl Serialize) {
        let key = key.into();
        let v = serde_json::to_value(value).unwrap_or_else(|e| {
            panic!("session state value for `{key}` failed to serialize to JSON: {e}")
        });
        self.shared.ops.lock().unwrap().writes.push((key, v));
    }

    /// Removes a state key. Applied like [`set_state`](Self::set_state).
    pub fn clear_state(&self, key: impl Into<String>) {
        self.set_state(key, Value::Null);
    }

    /// Records custom data in the session tree. It never enters the context.
    ///
    /// # Panics
    ///
    /// Panics if `data` fails to serialize to JSON.
    pub fn custom(&self, kind: impl Into<String>, data: impl Serialize) {
        let kind = kind.into();
        let v = serde_json::to_value(data)
            .unwrap_or_else(|e| panic!("custom record `{kind}` failed to serialize to JSON: {e}"));
        self.shared.ops.lock().unwrap().custom.push((kind, v));
    }

    /// Adds a note the model sees from its next request on.
    pub fn note(&self, text: impl Into<String>) {
        self.shared.ops.lock().unwrap().notes.push(text.into());
    }

    /// Adds a user message to the running turn at its next safe point, as
    /// [`Session::steer`](crate::Session::steer) does. The [`Input`](crate::hook::Input) hooks
    /// see it as [`InputKind::HookSteer`], so a step limit can tell it from a person's steer.
    /// To keep a turn going from a `TurnEnd` hook, return
    /// [`Next::Continue`](crate::hook::Next::Continue).
    pub fn steer(&self, text: impl Into<String>) {
        let mut queue = self.shared.queue.lock().unwrap();
        let q = Queued {
            id: new_id(),
            text: text.into(),
            kind: InputKind::HookSteer,
        };
        self.shared.queued(queue.running.as_deref(), &q);
        queue.steer.push(q);
    }

    /// Compacts at the next safe point: before the next model call (so a
    /// [`Recover::Retry`](crate::hook::Recover::Retry) runs on the compacted context), or once
    /// this hook returns when no turn is running. A later call replaces an earlier one.
    pub fn compact(&self, compactor: Arc<dyn Compactor>, focus: Option<String>) {
        self.shared.ops.lock().unwrap().compact = Some((compactor, focus));
    }

    /// Ends the running turn at the next safe point (before the next model call at the
    /// latest), as [`Error::Stopped`] with `kind` and `data`: what stopped it, in the hook's own
    /// terms, such as `"max_steps"` and the limit. To stop a model call or a tool that is
    /// running now, also abort the turn ([`abort`](Self::abort)): it still ends as stopped. The
    /// first stop of a turn wins. Outside turns it does nothing.
    pub fn stop(&self, kind: impl Into<String>, data: Value) {
        self.shared
            .ops
            .lock()
            .unwrap()
            .stop
            .get_or_insert_with(|| Stopped::new(kind, data));
    }

    /// Suspends the running turn at the next safe point (before the next model call at the
    /// latest), ending it cleanly as [`TurnOutcome::Suspended`](crate::TurnOutcome::Suspended)
    /// with `kind` and `data`. To cut a running model call short, also abort the turn
    /// ([`abort`](Self::abort)): it still ends as suspended. The first suspend of a turn wins (a
    /// [`stop`](Self::stop) takes precedence over a suspend). Outside turns it does nothing.
    pub fn suspend(&self, kind: impl Into<String>, data: Value) {
        self.shared
            .ops
            .lock()
            .unwrap()
            .suspend
            .get_or_insert_with(|| (kind.into(), data));
    }

    /// Every record in the session.
    pub async fn entries(&self) -> Result<Vec<Entry>, Error> {
        Ok(self.shared.rt.store.load(&self.shared.id).await?)
    }
}
