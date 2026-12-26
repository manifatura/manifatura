//! Asking whether an action may happen: the [`Authorize`] hook event.

use std::ops::ControlFlow;

use manifatura_core::{HookEvent, Tool, ToolCx};
use serde_json::Value;

use crate::asking::{Asking, as_shown};
use crate::{Action, Question};

/// Whether an [`Action`] may happen. [`Actions`](crate::Actions) asks it about every tool call,
/// as the call will run, and a tool asks it with [`authorize`] about what it finds while it
/// runs.
///
/// The rule of the event: every hook registered must allow. The first that denies or suspends
/// answers, and the rest aren't asked. With no hook registered, nothing objects, so the
/// action is allowed: what is checked is what the app registers. An app that leaves out its
/// policy or approval hooks runs every call, and nothing can tell it apart from one that
/// means to.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Authorize {
    /// What is asked about.
    pub action: Action,
    /// The tool, when the action is a tool call.
    pub tool: Option<Tool>,
    /// What the hooks before this one want answered.
    pub asks: Vec<Question>,
}

impl Authorize {
    /// Asks about `action`.
    pub fn new(action: impl Into<Action>) -> Self {
        Self {
            action: action.into(),
            tool: None,
            asks: Vec::new(),
        }
    }

    /// Says which tool the call runs.
    pub fn tool(mut self, tool: Tool) -> Self {
        self.tool = Some(tool);
        self
    }
}

/// The answer to an [`Authorize`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Authorization {
    /// It may happen; the next hook is asked too.
    Allow,
    /// It may not: why, in the hook's words.
    Deny(String),
    /// It may, once these are answered. A hook asks one ([`ask`](Self::ask)); the rest are
    /// still heard, so one that refuses ends it with nobody asked.
    Ask(Vec<Question>),
    /// Not now: the call ends [`ToolFailure::Suspended`](manifatura_core::ToolFailure::Suspended)
    /// with `kind` and `data`, and the turn pauses.
    Suspend {
        /// What it waits for.
        kind: String,
        /// What it needs to go on.
        data: Value,
    },
}

impl Authorization {
    /// Asks `question` first.
    pub fn ask(question: Question) -> Self {
        Self::Ask(vec![question])
    }
}

impl HookEvent for Authorize {
    type Out = Authorization;

    /// The last hook's answer joins what the others asked.
    const KEEP_LAST: bool = true;

    fn keep(&self) -> Option<Self> {
        Some(self.clone())
    }

    fn next(out: Authorization, kept: Option<Self>) -> ControlFlow<Authorization, Self> {
        match (out, kept) {
            (Authorization::Allow, Some(e)) => ControlFlow::Continue(e),
            (Authorization::Ask(questions), Some(mut e)) => {
                e.asks.extend(questions);
                ControlFlow::Continue(e)
            }
            (out, _) => ControlFlow::Break(out),
        }
    }

    fn finish(self) -> Authorization {
        match self.asks.is_empty() {
            true => Authorization::Allow,
            false => Authorization::Ask(self.asks),
        }
    }
}

/// Asks the session's [`Authorize`] hooks about `action`, from inside a tool, for what it
/// finds while it runs: a redirect to another host, each command of a script. A tool never
/// asks about its own call: [`Actions`](crate::Actions) has done that before it runs.
pub async fn authorize(cx: &ToolCx, action: impl Into<Action>) -> Authorization {
    settled(cx, Authorize::new(action)).await.0
}

/// Asks the hooks, then whoever answers what they leave open: never [`Authorization::Ask`].
/// Gives what was asked too, as it was shown.
pub(crate) async fn settled(cx: &ToolCx, event: Authorize) -> (Authorization, Vec<Question>) {
    let action = event.action.clone();
    match cx.run(event).await {
        Authorization::Ask(questions) => {
            let shown = as_shown(&questions);
            (cx.run(Asking { action, questions }).await, shown)
        }
        answer => (answer, Vec::new()),
    }
}
