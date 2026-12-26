//! [`Actions`]: the tool runner that asks about each call and keeps a journal of it.

use std::any::Any;
use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use manifatura_core::{
    HookCx, Hooks, SessionId, Tool, ToolCall, ToolCx, ToolFailure, ToolOutcome, ToolRunner, hook,
};
use serde_json::json;

use crate::asking::{Callback, asking};
use crate::authorize::settled;
use crate::journal::{CallKey, Found, Journal, JournalError, Recorded, Restart};
use crate::{
    Action, Answer, Approvals, Approver, Authorization, Authorize, MemoryJournal, Request,
    tool_alias,
};

/// Runs each tool call the same way, in this order:
///
/// 1. **Replay.** If the journal has the call, a completed one gives back its outcome and
///    writes and doesn't run; a started one does what the journal says; a changed one (another
///    tool or other input under the same key) suspends. A turn aborted while the journal looks
///    the call up stops the lookup, and the call is [`ToolFailure::Interrupted`].
/// 2. **Authorize.** It asks the [`Authorize`] hooks about the call as it will run, then puts
///    what they ask to whoever answers. A denial becomes [`ToolFailure::Denied`]; a suspension, [`ToolFailure::Suspended`]. A turn
///    aborted before they answer stops the hooks waiting, and the call, which never ran, is
///    [`ToolFailure::Interrupted`].
/// 3. **Mark started** in the journal.
/// 4. **Run** the tool.
/// 5. **Record** its outcome, before any `ToolResult` hook words it, with what it wrote.
///
/// A journal error at any step suspends the call (`kind` `journal`) rather than run it
/// unrecorded.
///
/// It composes three choices, each its own piece:
///
/// - what needs approval: [`authorize`](Self::authorize), with a policy or `Authorize` hooks;
/// - who answers: [`approvals`](Self::approvals), [`on_approval`](Self::on_approval) or an
///   [`approver`](Self::approver). With none, a call that needs approval is suspended
///   (`no_approver`);
/// - what is kept: [`journal`](Self::journal), in memory unless set.
///
/// Set it as the runtime's runner, or an agent's; it brings the hooks it needs.
///
/// ```
/// use manifatura_actions::{Actions, Answer, ask};
/// use manifatura_core::Runtime;
///
/// let runtime = Runtime::builder()
///     .runner(
///         Actions::new()
///             .authorize(ask(["exec_command"]))
///             .on_approval(|_| async { Answer::Allow }),
///     )
///     .build();
/// # let _ = runtime;
/// ```
#[derive(Clone)]
pub struct Actions {
    /// The app's rules, in the order given.
    rules: Hooks,
    /// Who answers what they ask.
    approver: Option<Arc<dyn Approver>>,
    journal: Arc<dyn Journal>,
    /// The same journal, to find by type.
    any: Arc<dyn Any + Send + Sync>,
    /// The calls it suspended, by session, until they run.
    suspended: Arc<Mutex<HashSet<(SessionId, String)>>>,
}

impl std::fmt::Debug for Actions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Actions")
            .field("suspended", &self.suspended.lock().unwrap().len())
            .finish_non_exhaustive()
    }
}

impl Default for Actions {
    fn default() -> Self {
        Self::new()
    }
}

impl Actions {
    /// Asks the [`Authorize`] hooks about each call, and keeps each in a
    /// [`MemoryJournal`](crate::MemoryJournal), for as long as the process runs.
    pub fn new() -> Self {
        let journal = Arc::new(MemoryJournal::new());
        Self {
            rules: Hooks::new(),
            approver: None,
            any: journal.clone(),
            journal,
            suspended: Arc::default(),
        }
    }

    /// Adds rules: [`Authorize`] hooks, or what turns into them, such as a policy. Every one is
    /// heard: any that refuses decides, and what the others ask is asked after.
    pub fn authorize(mut self, rules: impl Into<Hooks>) -> Self {
        self.rules.extend(rules.into());
        self
    }

    /// Who answers what the rules ask.
    pub fn approver(mut self, approver: impl Approver) -> Self {
        self.approver = Some(Arc::new(approver));
        self
    }

    /// Asks through `approvals`, whose requests any client answers.
    pub fn approvals(self, approvals: &Approvals) -> Self {
        self.approver(approvals.clone())
    }

    /// Asks through a callback.
    pub fn on_approval<F, Fut>(self, ask: F) -> Self
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Answer> + Send + 'static,
    {
        self.approver(Callback(ask))
    }

    /// Keeps each call in `journal`, and brings its hooks.
    pub fn journal(mut self, journal: impl Journal) -> Self {
        let journal = Arc::new(journal);
        self.any = journal.clone();
        self.journal = journal;
        self
    }

    /// Its journal, when it is a `J`: for hooks that need a journal of their own kind.
    pub fn journal_as<J: Journal>(&self) -> Option<&J> {
        self.any.downcast_ref()
    }

    /// Whether it suspended the call `call` of `session`, and the call hasn't run since.
    pub fn suspended(&self, session: &SessionId, call: &str) -> bool {
        self.suspended
            .lock()
            .unwrap()
            .contains(&(session.clone(), call.to_string()))
    }

    fn set_suspended(&self, session: &SessionId, call: &str, on: bool) {
        let mut s = self.suspended.lock().unwrap();
        let key = (session.clone(), call.to_string());
        if on {
            s.insert(key);
        } else {
            s.remove(&key);
        }
    }
}

fn journal_failure(e: JournalError) -> ToolOutcome {
    Err(ToolFailure::Suspended {
        kind: "journal".into(),
        data: json!({ "error": e.to_string() }),
    })
}

#[async_trait]
impl ToolRunner for Actions {
    fn hooks(&self) -> Hooks {
        self.rules
            .clone()
            .and(asking(self.approver.clone(), self.journal.clone()))
            .and(self.journal.hooks())
            .and(required())
    }

    async fn run(&self, call: &ToolCall, tool: &Tool, cx: ToolCx) -> ToolOutcome {
        let journal = &self.journal;
        let key = CallKey::new(
            cx.session_id().clone(),
            cx.message_entry().unwrap_or_default(),
            call.id.clone(),
        );

        // An abort ends the lookup, which may be the app's own, such as asking another system
        // whether a call that started took effect.
        let found = tokio::select! {
            f = journal.lookup(&key, call) => f,
            _ = cx.abort().aborted() => return Err(ToolFailure::Interrupted),
        };
        match found {
            Err(e) => return journal_failure(e),
            Ok(Found::Completed(r)) => {
                for (k, v) in r.state_writes {
                    cx.set_state(k, v);
                }
                for (kind, data) in r.custom {
                    cx.custom(kind, data);
                }
                return r.outcome;
            }
            Ok(Found::Started(Restart::Answer(outcome))) => return outcome,
            Ok(Found::Changed) => {
                return Err(ToolFailure::Suspended {
                    kind: "changed_call".into(),
                    data: json!({ "call": call.id, "tool": call.name }),
                });
            }
            Ok(Found::New | Found::Started(Restart::RunAgain)) => {}
        }

        let mut action = Action::from(call);
        action.alias = tool_alias(tool);
        // An abort ends the wait for an answer: the call never ran, so it is interrupted.
        let (authorization, asked) = tokio::select! {
            a = settled(&cx, Authorize::new(action).tool(tool.clone())) => a,
            _ = cx.abort().aborted() => return Err(ToolFailure::Interrupted),
        };
        match authorization {
            Authorization::Allow => {}
            Authorization::Deny(reason) => return Err(ToolFailure::Denied { reason }),
            Authorization::Ask(_) => unreachable!("questions were asked"),
            Authorization::Suspend { kind, data } => {
                self.set_suspended(cx.session_id(), &call.id, true);
                return Err(ToolFailure::Suspended { kind, data });
            }
        }
        self.set_suspended(cx.session_id(), &call.id, false);

        if let Err(e) = journal.start_approved(&key, call, &asked).await {
            return journal_failure(e);
        }
        let outcome = tool.call(call.input.clone(), cx.clone()).await;
        let recorded = Recorded {
            outcome: outcome.clone(),
            state_writes: cx.state_writes(),
            custom: cx.custom_records(),
        };
        if let Err(e) = journal.record(&key, call, &recorded).await {
            return journal_failure(e);
        }
        outcome
    }
}

/// The hooks every bundle of rules brings, such as [`ask`](crate::ask) and a policy's, for when
/// it is registered on an agent: registering several of them is harmless.
///
/// - At the start of a turn, it stops the turn (`Error::Stopped`, kind `no_actions_runner`)
///   when the session's runner isn't [`Actions`]: [`Authorize`] hooks would never be asked.
/// - When a turn resumes with calls unanswered, it continues them when [`Actions`] suspended
///   one of them in this process. [`Actions`] replays the batch's finished calls from its
///   journal and asks about the suspended one again. After a restart it knows of none, and
///   leaves them to other hooks (a durable journal's), or to be interrupted.
pub fn required() -> Hooks {
    Hooks::new()
        .on(|_: hook::TurnStart, cx: HookCx| async move {
            if cx.runner::<Actions>().is_none() {
                cx.stop(
                    "no_actions_runner",
                    json!({ "session": cx.session_id().to_string() }),
                );
            }
        })
        .on(|e: hook::UnfinishedCalls, cx: HookCx| async move {
            let ours = cx
                .runner::<Actions>()
                .is_some_and(|a| e.calls.iter().any(|c| a.suspended(cx.session_id(), &c.id)));
            if ours {
                hook::UnfinishedDecision::Continue(e.tools)
            } else {
                hook::UnfinishedDecision::Interrupt
            }
        })
}
