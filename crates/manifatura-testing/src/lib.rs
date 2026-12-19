//! Test helpers for manifatura apps, hook bundles, envs and stores, built on manifatura's public
//! traits:
//!
//! - [`ScriptedProvider`] plays the model from a script, and can fail on purpose: break a
//!   stream, end it early, or never answer.
//! - [`FailingStore`] fails a store's writes or sessions when told to.
//! - [`MemoryEnv`] keeps files in memory, and fails an operation on a path when told to.
//! - [`tools`] has tools that misbehave.
//! - [`EnvChecks`], [`StoreChecks`] and [`RunnerChecks`] check an
//!   [`Env`](manifatura_core::Env), a [`Store`](manifatura_core::Store) or a
//!   [`ToolRunner`](manifatura_core::ToolRunner) against everything its docs promise;
//!   `JournalChecks` (feature `actions`) does the same for a journal of `manifatura-actions`.

#![warn(missing_debug_implementations, missing_docs)]

mod env;
mod env_checks;
#[cfg(feature = "actions")]
mod journal_checks;
pub(crate) mod report;
mod runner_checks;
mod store_checks;
pub use env::{EnvOp, MemoryEnv};
pub use env_checks::{EnvChecks, Fresh};
#[cfg(feature = "actions")]
pub use journal_checks::JournalChecks;
pub use report::{Failure, Report, Skipped};
pub use runner_checks::RunnerChecks;
pub use store_checks::StoreChecks;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde_json::Value;

use manifatura_core::ModelInfo;
use manifatura_core::{Abort, Provider};
use manifatura_core::{
    Content, ErrorKind, Message, ModelRequest, Response, Role, StopReason, StreamEvent, Usage,
};

type Script = Box<dyn FnMut(&ModelRequest) -> Answer + Send>;

/// What one model call does.
enum Answer {
    /// Streams the response's text, then the response.
    Respond(Response),
    /// Streams these deltas, then ends without a final response.
    Ends(Vec<String>),
    /// Never answers; ends with `StopReason::Aborted` once the call is aborted.
    Hangs,
}

/// Answers each model call with the next scripted response and records every request.
#[derive(Clone, Default)]
pub struct ScriptedProvider {
    inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for ScriptedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("ScriptedProvider")
            .field("scripted", &inner.script.len())
            .field("requests", &inner.requests.len())
            .finish()
    }
}

#[derive(Default)]
struct Inner {
    script: VecDeque<Script>,
    fallback: Option<Script>,
    requests: Vec<ModelRequest>,
    models: Vec<ModelInfo>,
}

impl ScriptedProvider {
    /// The script, even after a step panicked: one panicking step fails its own call only.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A provider with nothing scripted yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replies with text and stops.
    pub fn text(self, text: &str) -> Self {
        self.respond(reply(vec![Content::text(text)], StopReason::Stop))
    }

    /// Calls one tool.
    pub fn call(self, name: &str, input: Value) -> Self {
        self.calls(&[(name, input)])
    }

    /// Calls several tools in one message.
    pub fn calls(self, calls: &[(&str, Value)]) -> Self {
        let n = self.lock().script.len();
        let content = calls
            .iter()
            .enumerate()
            .map(|(i, (name, input))| Content::ToolCall {
                id: format!("call_{n}_{i}"),
                name: name.to_string(),
                input: input.clone(),
            })
            .collect();
        self.respond(reply(content, StopReason::ToolUse))
    }

    /// Replies with `response`.
    pub fn respond(self, response: Response) -> Self {
        self.with(move |_| response.clone())
    }

    /// A response computed from the request.
    pub fn with(self, mut f: impl FnMut(&ModelRequest) -> Response + Send + 'static) -> Self {
        self.answer(move |r| Answer::Respond(f(r)))
    }

    /// Streams `text`, then fails as a broken stream does: a [`ErrorKind::Network`] error,
    /// with what streamed so far as the message.
    pub fn breaks_after(self, text: &str, error: &str) -> Self {
        let mut r = Response::error(ErrorKind::Network, error);
        r.message = Message::new(Role::Assistant, vec![Content::text(text)]);
        self.respond(r)
    }

    /// Streams `text`, then ends without a final response.
    pub fn ends_after(self, text: &str) -> Self {
        let text = text.to_string();
        self.answer(move |_| Answer::Ends(vec![text.clone()]))
    }

    /// Never answers: only aborting the call ends it, with [`StopReason::Aborted`].
    pub fn hangs(self) -> Self {
        self.answer(|_| Answer::Hangs)
    }

    fn answer(self, f: impl FnMut(&ModelRequest) -> Answer + Send + 'static) -> Self {
        self.lock().script.push_back(Box::new(f));
        self
    }

    /// Answers every request once the script is used up.
    pub fn fallback(self, mut f: impl FnMut(&ModelRequest) -> Response + Send + 'static) -> Self {
        self.lock().fallback = Some(Box::new(move |r| Answer::Respond(f(r))));
        self
    }

    /// Serves a model described by `info`: [`Provider::model_info`] and [`Provider::models`]
    /// answer with it.
    pub fn model(self, info: ModelInfo) -> Self {
        self.lock().models.push(info);
        self
    }

    /// Every request the provider was sent, in order.
    pub fn requests(&self) -> Vec<ModelRequest> {
        self.lock().requests.clone()
    }
}

/// An assistant response with the given content and stop reason, reporting no usage.
pub fn reply(content: Vec<Content>, stop: StopReason) -> Response {
    Response {
        message: Message::new(Role::Assistant, content),
        stop,
        // Zero usage: the runtime then estimates context size from the messages themselves.
        usage: Usage::default(),
    }
}

impl Provider for ScriptedProvider {
    fn stream(&self, req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        let mut inner = self.lock();
        // Recorded first, so a test sees the request even when its step panics.
        inner.requests.push(req.clone());
        let answer = match (inner.script.pop_front(), &mut inner.fallback) {
            (Some(mut f), _) => f(&req),
            (None, Some(f)) => f(&req),
            (None, None) => Answer::Respond(Response::error(ErrorKind::Other, "script exhausted")),
        };
        let resp = match answer {
            Answer::Respond(resp) => resp,
            Answer::Ends(deltas) => {
                return futures_util::stream::iter(deltas.into_iter().map(StreamEvent::TextDelta))
                    .boxed();
            }
            Answer::Hangs => {
                return futures_util::stream::once(async move {
                    abort.aborted().await;
                    StreamEvent::Done(reply(Vec::new(), StopReason::Aborted))
                })
                .boxed();
            }
        };
        let mut events: Vec<StreamEvent> = resp
            .message
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text, .. } => Some(StreamEvent::TextDelta(text.clone())),
                _ => None,
            })
            .collect();
        events.push(StreamEvent::Done(resp));
        futures_util::stream::iter(events).boxed()
    }

    fn default_model(&self) -> Option<String> {
        Some("scripted".into())
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        let inner = self.lock();
        inner.models.iter().find(|m| m.id == model).cloned()
    }

    fn models(
        &self,
    ) -> futures_util::future::BoxFuture<'_, Result<Vec<ModelInfo>, manifatura_core::ProviderError>>
    {
        let models = self.lock().models.clone();
        Box::pin(async move { Ok(models) })
    }
}

/// A store that fails when told to: the next append of a batch, or every write and read of one
/// session. Everything else goes to the store it wraps.
///
/// ```
/// use std::sync::Arc;
/// use manifatura_core::MemoryStore;
/// use manifatura_testing::FailingStore;
///
/// let store = Arc::new(FailingStore::new(MemoryStore::new()));
/// // The next batch of two entries or more keeps its first entry, then fails.
/// store.fail_next_append(2, 1);
/// ```
pub struct FailingStore {
    inner: Arc<dyn manifatura_core::Store>,
    plan: Mutex<Plan>,
}

#[derive(Default)]
struct Plan {
    /// The next append of at least `.0` entries keeps `.1` of them, then fails.
    next_append: Option<(usize, usize)>,
    /// Sessions whose appends and loads fail.
    broken: Vec<manifatura_core::SessionId>,
    /// Tests on a session's id: one that holds breaks the session.
    broken_where: Vec<IdTest>,
}

/// A test on a session's id.
type IdTest = Arc<dyn Fn(&manifatura_core::SessionId) -> bool + Send + Sync>;

impl std::fmt::Debug for FailingStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FailingStore").finish_non_exhaustive()
    }
}

impl FailingStore {
    /// Wraps `inner`, failing nothing yet.
    pub fn new(inner: impl manifatura_core::Store + 'static) -> Self {
        Self {
            inner: Arc::new(inner),
            plan: Mutex::default(),
        }
    }

    /// The next append of at least `min` entries stores the first `kept` of them, then fails,
    /// as a disk filling up halfway through a batch does.
    pub fn fail_next_append(&self, min: usize, kept: usize) {
        self.plan.lock().unwrap().next_append = Some((min, kept));
    }

    /// Every append and load of `session` fails, until [`heal`](Self::heal).
    pub fn break_session(&self, session: &manifatura_core::SessionId) {
        self.plan.lock().unwrap().broken.push(session.clone());
    }

    /// Every append and load of a session whose id passes `test` fails, until
    /// [`heal`](Self::heal): for sessions whose ids aren't known in advance, such as a child's.
    pub fn break_where(
        &self,
        test: impl Fn(&manifatura_core::SessionId) -> bool + Send + Sync + 'static,
    ) {
        self.plan.lock().unwrap().broken_where.push(Arc::new(test));
    }

    /// Fails nothing more.
    pub fn heal(&self) {
        *self.plan.lock().unwrap() = Plan::default();
    }

    fn broken(
        &self,
        session: &manifatura_core::SessionId,
    ) -> Result<(), manifatura_core::StoreError> {
        let plan = self.plan.lock().unwrap();
        if plan.broken.contains(session) || plan.broken_where.iter().any(|test| test(session)) {
            return Err(manifatura_core::StoreError::new(format!(
                "{session} is unreadable"
            )));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl manifatura_core::Store for FailingStore {
    async fn append(
        &self,
        session: &manifatura_core::SessionId,
        entries: &[manifatura_core::Entry],
    ) -> Result<(), manifatura_core::StoreError> {
        self.broken(session)?;
        let cut = {
            let mut plan = self.plan.lock().unwrap();
            match plan.next_append {
                Some((min, kept)) if entries.len() >= min => {
                    plan.next_append = None;
                    Some(kept.min(entries.len()))
                }
                _ => None,
            }
        };
        if let Some(kept) = cut {
            self.inner.append(session, &entries[..kept]).await?;
            return Err(manifatura_core::StoreError::new("disk full"));
        }
        self.inner.append(session, entries).await
    }
    async fn load(
        &self,
        session: &manifatura_core::SessionId,
    ) -> Result<Vec<manifatura_core::Entry>, manifatura_core::StoreError> {
        self.broken(session)?;
        self.inner.load(session).await
    }
    async fn list(&self) -> Result<Vec<manifatura_core::SessionMeta>, manifatura_core::StoreError> {
        self.inner.list().await
    }
    async fn delete(
        &self,
        session: &manifatura_core::SessionId,
    ) -> Result<bool, manifatura_core::StoreError> {
        self.inner.delete(session).await
    }
    async fn claim(
        &self,
        session: &manifatura_core::SessionId,
    ) -> Result<(), manifatura_core::StoreError> {
        self.inner.claim(session).await
    }
    async fn release(&self, session: &manifatura_core::SessionId) {
        self.inner.release(session).await;
    }
}

/// Tools that misbehave on purpose, to test what the loop and an app do about it.
pub mod tools {
    use std::time::Duration;

    use serde_json::json;

    use manifatura_core::{Tool, ToolCx};

    /// A tool that panics when called.
    pub fn panics(name: &str) -> Tool {
        Tool::new(name, "Panics.").run_json(json!({"type": "object"}), |_, _| async {
            panic!("the tool broke");
            #[allow(unreachable_code)]
            Ok("")
        })
    }

    /// A tool that runs for `runs_for` and ignores the turn being aborted.
    pub fn ignores_abort(name: &str, runs_for: Duration) -> Tool {
        Tool::new(name, "Ignores aborts.").run_json(
            json!({"type": "object"}),
            move |_, _| async move {
                tokio::time::sleep(runs_for).await;
                Ok("finished anyway")
            },
        )
    }

    /// A tool that runs until the turn is aborted, then returns.
    pub fn waits_for_abort(name: &str) -> Tool {
        Tool::new(name, "Waits for the abort.").run_json(
            json!({"type": "object"}),
            |_, cx: ToolCx| async move {
                cx.abort().aborted().await;
                Ok("stopped")
            },
        )
    }
}
