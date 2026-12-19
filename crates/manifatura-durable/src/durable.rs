use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use manifatura_core::{Event, HookCx, Hooks, Role, SessionId, ToolCall, ToolFailure, hook, new_id};
use serde_json::{Value, json};

use crate::journal::{BatchKey, CallRecord, Journal, JournalError, PendingWait, WaitDecision};

/// What [`Durable`] should do when a tool call was marked [`CallRecord::Started`] before a crash
/// and has no [`CallRecord::Completed`] record.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum CrashRecovery {
    /// Safe to run the tool call again (use for idempotent/read-only tools).
    Retry,
    /// Do not re-run the tool call; deny it with `reason` so the model can decide next steps.
    Deny(String),
    /// Suspend the turn with a durable wait so a human or operator can choose whether to retry,
    /// deny, or supply a result.
    Suspend {
        /// Suspension kind (for example, `"durable.interrupted"`).
        kind: String,
        /// Additional structured context for the operator.
        data: Value,
    },
}

/// Decision returned by a [`Gate`] on a brand-new tool call before execution begins.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum GateDecision {
    /// Allow the tool call to proceed.
    Allow,
    /// Deny the tool call with `reason`.
    Deny(String),
    /// Suspend the turn with a durable wait (`kind`, `data`) persisted in the [`Journal`].
    Suspend {
        /// Suspension kind (for example, `"approval"`).
        kind: String,
        /// Structured context attached to the pending wait.
        data: Value,
    },
}

type RecoveryFn = Arc<dyn Fn(&ToolCall) -> CrashRecovery + Send + Sync>;
type GateFn = Arc<dyn Fn(&ToolCall, &HookCx) -> GateDecision + Send + Sync>;

/// A synchronous decision gate evaluated by [`Durable`] on each unseen tool call before writing
/// [`CallRecord::Started`].
#[derive(Clone)]
pub struct Gate {
    f: GateFn,
}

impl Gate {
    /// Builds a gate from a predicate/classifier function.
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&ToolCall, &HookCx) -> GateDecision + Send + Sync + 'static,
    {
        Self { f: Arc::new(f) }
    }

    fn eval(&self, call: &ToolCall, cx: &HookCx) -> GateDecision {
        (self.f)(call, cx)
    }
}

impl fmt::Debug for Gate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gate").finish_non_exhaustive()
    }
}

/// Durable execution coordinator and [`Hooks`] factory.
///
/// Attach [`Durable::hooks`] to an `Agent` or `Runtime`. When a process crashes or a turn
/// suspends mid-batch:
/// - Tool calls that already completed are replayed via `ToolDecision::Result` (along with their
///   recorded `ToolCx::set_state` writes and custom records) without re-executing.
/// - Tool calls that were in flight (`Started` without `Completed`) obey the configured
///   [`CrashRecovery`] policy (default: suspend for human/operator confirmation so side effects
///   are never silently double-executed).
/// - Tool calls waiting on a [`Gate`] suspend cleanly via `ToolDecision::Suspend` and resume once
///   answered in the [`Journal`].
/// - Once `Role::Tool` commits to `Store`, the batch's ephemeral journal entries are garbage
///   collected automatically.
#[derive(Clone)]
pub struct Durable {
    journal: Arc<dyn Journal>,
    idempotent: Arc<HashSet<String>>,
    recovery: Option<RecoveryFn>,
    gates: Vec<Gate>,
    /// Tracks the active `BatchKey` per session so `Event::MessageAppended(Role::Tool)` can GC it.
    active_batches: Arc<Mutex<HashMap<SessionId, BatchKey>>>,
}

impl fmt::Debug for Durable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Durable")
            .field("idempotent", &self.idempotent)
            .field("gates", &self.gates.len())
            .field("custom_recovery", &self.recovery.is_some())
            .finish_non_exhaustive()
    }
}

impl Durable {
    /// Creates a durable coordinator backed by `journal`.
    ///
    /// By default, any tool call found in `Started` without `Completed` after a crash suspends
    /// with `kind = "durable.interrupted"` so side effects are never blindly re-run. Configure
    /// safe retries with [`idempotent_tools`](Self::idempotent_tools) or
    /// [`on_crash`](Self::on_crash).
    pub fn new(journal: Arc<dyn Journal>) -> Self {
        Self {
            journal,
            idempotent: Arc::new(HashSet::new()),
            recovery: None,
            gates: Vec::new(),
            active_batches: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Marks tool names as safe to retry automatically if a process crashes mid-call.
    pub fn idempotent_tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut set = (*self.idempotent).clone();
        for name in names {
            set.insert(name.into());
        }
        self.idempotent = Arc::new(set);
        self
    }

    /// Sets a custom crash-recovery classifier for calls found in [`CallRecord::Started`] without
    /// [`CallRecord::Completed`]. Checked after [`idempotent_tools`](Self::idempotent_tools).
    pub fn on_crash<F>(mut self, f: F) -> Self
    where
        F: Fn(&ToolCall) -> CrashRecovery + Send + Sync + 'static,
    {
        self.recovery = Some(Arc::new(f));
        self
    }

    /// Appends a [`Gate`] evaluated in order on every brand-new tool call before it starts.
    pub fn gate(mut self, gate: Gate) -> Self {
        self.gates.push(gate);
        self
    }

    /// The underlying [`Journal`].
    pub fn journal(&self) -> &Arc<dyn Journal> {
        &self.journal
    }

    /// Answers a pending wait `token` in the journal, returning its [`PendingWait`] metadata (for
    /// example, to know which session to call `Session::resume()` on).
    pub async fn answer(
        &self,
        token: &str,
        decision: WaitDecision,
    ) -> Result<PendingWait, JournalError> {
        self.journal.answer_wait(token, decision).await
    }

    /// Lists currently pending waits in the journal, optionally filtered to one `session`.
    pub async fn pending_waits(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, JournalError> {
        self.journal.list_waiting(session).await
    }

    fn classify_crash(&self, call: &ToolCall) -> CrashRecovery {
        if self.idempotent.contains(&call.name) {
            return CrashRecovery::Retry;
        }
        if let Some(f) = &self.recovery {
            return f(call);
        }
        CrashRecovery::Suspend {
            kind: "durable.interrupted".into(),
            data: json!({
                "call_id": call.id,
                "tool": call.name,
                "input": call.input,
            }),
        }
    }

    /// Builds the composable [`Hooks`] bundle to attach to an `Agent` or `Runtime`.
    ///
    /// When composing with external `ToolCall` hooks such as `manifatura-policy` or
    /// `actions::Approvals`, use [`wrap`](Self::wrap) instead so completed calls replay *before*
    /// policy prompts and `Started` is only written *after* policy allows the call.
    pub fn hooks(&self) -> Hooks {
        self.wrap(Hooks::new())
    }

    /// Wraps `inner` `ToolCall` hooks (such as `policy.tool_calls(&approvals)`) between
    /// `Durable`'s replay/recovery stage and its write-ahead `Started` / gate stage:
    ///
    /// 1. **Before `inner`:** replays `Completed`, `Denied`, `Waiting`, and `Answered` calls (so
    ///    `inner` never re-prompts for already-finished calls) and applies [`CrashRecovery`] for
    ///    previously `Started` calls. Unseen calls pass through *without* writing `Started`.
    /// 2. **`inner`:** runs policy rules or interactive approval modals. If the process exits
    ///    while `inner` is waiting on a modal, no false `Started` marker exists in the [`Journal`].
    /// 3. **After `inner`:** evaluates any configured [`Gate`]s, writes write-ahead
    ///    [`CallRecord::Started`] right before execution, checkpoints each `ToolResult`, and clears
    ///    the batch once `Role::Tool` commits.
    pub fn wrap(&self, inner: Hooks) -> Hooks {
        let durable_before = self.clone();
        let durable_after = self.clone();
        let durable_result = self.clone();
        let durable_event = self.clone();

        let mut hooks = Hooks::new()
            .on(|e: hook::UnfinishedCalls, _cx: HookCx| async move {
                hook::UnfinishedDecision::Continue(e.tools)
            })
            .on(move |e: hook::ToolCall, cx: HookCx| {
                let durable = durable_before.clone();
                async move { durable.on_tool_call_before(e, &cx).await }
            });
        hooks.extend(inner);
        hooks
            .on(move |e: hook::ToolCall, cx: HookCx| {
                let durable = durable_after.clone();
                async move { durable.on_tool_call_after(e, &cx).await }
            })
            .on(move |e: hook::ToolResult, cx: HookCx| {
                let durable = durable_result.clone();
                async move { durable.on_tool_result(e, &cx).await }
            })
            .on(move |ev: Event, cx: HookCx| {
                let durable = durable_event.clone();
                async move {
                    if let Event::MessageAppended { message, .. } = ev
                        && message.role == Role::Tool
                    {
                        durable.on_tool_batch_committed(cx.session_id()).await;
                    }
                }
            })
    }

    fn batch_key(cx: &HookCx) -> Option<BatchKey> {
        let msg = cx.last_message_entry()?;
        Some(BatchKey::new(
            cx.session_id().clone(),
            msg,
            cx.last_branch().map(str::to_string),
        ))
    }

    async fn on_tool_call_before(&self, e: hook::ToolCall, cx: &HookCx) -> hook::ToolDecision {
        let Some(key) = Self::batch_key(cx) else {
            return hook::ToolDecision::Run(e);
        };
        self.active_batches
            .lock()
            .unwrap()
            .insert(cx.session_id().clone(), key.clone());

        let batch = match self.journal.load_batch(&key).await {
            Ok(b) => b,
            Err(err) => return journal_suspend(&e.call, err),
        };

        match batch.get(&e.call.id) {
            Some(CallRecord::Completed {
                result,
                state_writes,
                custom,
            }) => {
                for (k, v) in state_writes {
                    if v.is_null() {
                        cx.clear_state(k.clone());
                    } else {
                        cx.set_state(k.clone(), v.clone());
                    }
                }
                for (kind, data) in custom {
                    cx.custom(kind.clone(), data.clone());
                }
                hook::ToolDecision::Result(result.clone())
            }
            Some(CallRecord::Denied { reason }) => hook::ToolDecision::Deny(reason.clone()),
            Some(CallRecord::Waiting { token, kind, data }) => hook::ToolDecision::Suspend {
                kind: kind.clone(),
                data: suspend_payload(token, &e.call, data),
            },
            Some(CallRecord::Answered { decision, .. }) => match decision.clone() {
                WaitDecision::Allow => hook::ToolDecision::Run(e),
                WaitDecision::Deny { reason } => {
                    let _ = self
                        .journal
                        .record_call(
                            &key,
                            &e.call.id,
                            &e.call.name,
                            CallRecord::Denied {
                                reason: reason.clone(),
                            },
                        )
                        .await;
                    hook::ToolDecision::Deny(reason)
                }
                WaitDecision::Result { result } => {
                    let _ = self
                        .journal
                        .record_call(
                            &key,
                            &e.call.id,
                            &e.call.name,
                            CallRecord::Completed {
                                result: result.clone(),
                                state_writes: Vec::new(),
                                custom: Vec::new(),
                            },
                        )
                        .await;
                    hook::ToolDecision::Result(result)
                }
            },
            Some(CallRecord::Started) => match self.classify_crash(&e.call) {
                CrashRecovery::Retry => hook::ToolDecision::Run(e),
                CrashRecovery::Deny(reason) => {
                    let _ = self
                        .journal
                        .record_call(
                            &key,
                            &e.call.id,
                            &e.call.name,
                            CallRecord::Denied {
                                reason: reason.clone(),
                            },
                        )
                        .await;
                    hook::ToolDecision::Deny(reason)
                }
                CrashRecovery::Suspend { kind, data } => {
                    let token = new_id();
                    if let Err(err) = self
                        .journal
                        .record_call(
                            &key,
                            &e.call.id,
                            &e.call.name,
                            CallRecord::Waiting {
                                token: token.clone(),
                                kind: kind.clone(),
                                data: data.clone(),
                            },
                        )
                        .await
                    {
                        return journal_suspend(&e.call, err);
                    }
                    hook::ToolDecision::Suspend {
                        kind,
                        data: suspend_payload(&token, &e.call, &data),
                    }
                }
            },
            None => hook::ToolDecision::Run(e),
        }
    }

    async fn on_tool_call_after(&self, e: hook::ToolCall, cx: &HookCx) -> hook::ToolDecision {
        let Some(key) = Self::batch_key(cx) else {
            return hook::ToolDecision::Run(e);
        };
        let batch = match self.journal.load_batch(&key).await {
            Ok(b) => b,
            Err(err) => return journal_suspend(&e.call, err),
        };
        match batch.get(&e.call.id) {
            Some(CallRecord::Started) => hook::ToolDecision::Run(e),
            Some(CallRecord::Answered {
                decision: WaitDecision::Allow,
                ..
            }) => {
                if let Err(err) = self
                    .journal
                    .record_call(&key, &e.call.id, &e.call.name, CallRecord::Started)
                    .await
                {
                    return journal_suspend(&e.call, err);
                }
                hook::ToolDecision::Run(e)
            }
            _ => {
                for gate in &self.gates {
                    match gate.eval(&e.call, cx) {
                        GateDecision::Allow => {}
                        GateDecision::Deny(reason) => {
                            let _ = self
                                .journal
                                .record_call(
                                    &key,
                                    &e.call.id,
                                    &e.call.name,
                                    CallRecord::Denied {
                                        reason: reason.clone(),
                                    },
                                )
                                .await;
                            return hook::ToolDecision::Deny(reason);
                        }
                        GateDecision::Suspend { kind, data } => {
                            let token = new_id();
                            if let Err(err) = self
                                .journal
                                .record_call(
                                    &key,
                                    &e.call.id,
                                    &e.call.name,
                                    CallRecord::Waiting {
                                        token: token.clone(),
                                        kind: kind.clone(),
                                        data: data.clone(),
                                    },
                                )
                                .await
                            {
                                return journal_suspend(&e.call, err);
                            }
                            return hook::ToolDecision::Suspend {
                                kind,
                                data: suspend_payload(&token, &e.call, &data),
                            };
                        }
                    }
                }
                if let Err(err) = self
                    .journal
                    .record_call(&key, &e.call.id, &e.call.name, CallRecord::Started)
                    .await
                {
                    return journal_suspend(&e.call, err);
                }
                hook::ToolDecision::Run(e)
            }
        }
    }

    async fn on_tool_result(&self, e: hook::ToolResult, cx: &HookCx) -> hook::ToolResult {
        let Some(key) = Self::batch_key(cx) else {
            return e;
        };
        let record = match &e.result {
            Ok(r) => CallRecord::Completed {
                result: r.clone(),
                state_writes: e.state_writes.clone(),
                custom: e.custom.clone(),
            },
            Err(ToolFailure::Denied { reason }) => CallRecord::Denied {
                reason: reason.clone(),
            },
            // Interrupted / Panicked / UnknownTool / InvalidInput: do not overwrite a `Started`
            // marker with `Completed` when interrupted; record non-interrupted failures as
            // completed error results only if the call actually failed deterministically.
            Err(ToolFailure::Interrupted) => return e,
            Err(other) => CallRecord::Completed {
                result: manifatura_core::ToolResult::error(other.to_string()),
                state_writes: Vec::new(),
                custom: Vec::new(),
            },
        };
        let _ = self
            .journal
            .record_call(&key, &e.call.id, &e.call.name, record)
            .await;
        e
    }

    async fn on_tool_batch_committed(&self, session: &SessionId) {
        let key = self.active_batches.lock().unwrap().remove(session);
        if let Some(key) = key {
            let _ = self.journal.clear_batch(&key).await;
        }
    }
}

fn suspend_payload(token: &str, call: &ToolCall, data: &Value) -> Value {
    json!({
        "token": token,
        "call_id": call.id,
        "tool": call.name,
        "data": data,
    })
}

fn journal_suspend(call: &ToolCall, err: JournalError) -> hook::ToolDecision {
    hook::ToolDecision::Suspend {
        kind: "durable.journal_error".into(),
        data: json!({
            "call_id": call.id,
            "tool": call.name,
            "error": err.to_string(),
        }),
    }
}
