//! [`Decided`]: what the policy concluded about an action, and why, as a hook event.

use std::ops::ControlFlow;
use std::sync::Arc;

use manifatura_actions::Action;
use manifatura_core::{Hooks, hook::HookEvent};
use serde_json::{Value, json};

use crate::{Entry, Policy, Verdict};

/// What the policy concluded about an action, and why: a hook event run when it decides,
/// before the action goes ahead or is refused and before anyone is asked. [`Policy::hooks`]
/// runs it; every hook for it sees the same event, and is awaited. A call asked about again, as
/// when a suspended turn resumes, is decided again.
///
/// It is the policy's conclusion, not what became of the action: a person may refuse one that
/// asks, and another [`Authorize`](manifatura_actions::Authorize) hook one that is allowed.
///
/// ```
/// use manifatura_core::Agent;
/// use manifatura_policy::{Decided, Effect};
///
/// let agent = Agent::new("Be helpful.").on(|d: Decided, _cx| async move {
///     if d.verdict.effect == Effect::Allow {
///         println!("{} ran unasked: {:?}", d.action.name, d.verdict.rule);
///     }
/// });
/// # let _ = agent;
/// ```
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Decided {
    /// The action, as the policy saw it.
    pub action: Action,
    /// What it concluded: the effect, and the rules or the guard behind it. With no rule and
    /// no guard, a default decided.
    pub verdict: Verdict,
    /// The verdict asks, but an "always" given earlier covers the action, so nobody is asked.
    pub always: bool,
}

impl HookEvent for Decided {
    type Out = ();

    fn keep(&self) -> Option<Self> {
        Some(self.clone())
    }

    fn next(_: (), kept: Option<Self>) -> ControlFlow<(), Self> {
        match kept {
            Some(e) => ControlFlow::Continue(e),
            None => ControlFlow::Break(()),
        }
    }

    fn finish(self) {}
}

impl Policy {
    /// Hooks that record each decision `which` picks in the session, as a custom `policy`
    /// record the model never sees: the action's name, the call's id when it is a tool call,
    /// the effect, whether an "always" covers it, the guard, and the rule for the action and
    /// for each of its resources, with the agent and source it names. The input is left out;
    /// the resources, such as the commands of a line, are in it.
    ///
    /// It needs [`hooks`](Self::hooks) to run [`Decided`]. The
    /// session saves records once the batch of calls is over, so a crash in between can lose
    /// them. To keep a decision before its action runs, write it from a [`Decided`] hook.
    ///
    /// ```
    /// use manifatura_policy::{Effect, Policy};
    ///
    /// // What ran without anyone being asked.
    /// let hooks = Policy::new()
    ///     .record_decisions(|d| d.always || d.verdict.effect == Effect::Allow);
    /// # let _ = hooks;
    /// ```
    pub fn record_decisions(
        &self,
        which: impl Fn(&Decided) -> bool + Send + Sync + 'static,
    ) -> Hooks {
        let which = Arc::new(which);
        Hooks::new().on(move |d: Decided, cx| {
            if which(&d) {
                cx.custom("policy", record_of(&d));
            }
            async {}
        })
    }
}

fn record_of(d: &Decided) -> Value {
    let v = &d.verdict;
    let mut data = json!({ "action": d.action.name, "effect": v.effect });
    if let Some(id) = &d.action.call_id {
        data["call_id"] = json!(id);
    }
    if d.always {
        data["always"] = json!(true);
    }
    if let Some(guard) = &v.guard {
        data["guard"] = json!(guard);
    }
    if let Some(rule) = &v.rule {
        data["rule"] = rule_of(rule);
    }
    if !v.resources.is_empty() {
        data["resources"] = v
            .resources
            .iter()
            .map(|(resource, rule)| match rule {
                Some(rule) => json!({ "resource": resource, "rule": rule_of(rule) }),
                None => json!({ "resource": resource }),
            })
            .collect();
    }
    data
}

fn rule_of(e: &Entry) -> Value {
    let mut rule = json!({ "rule": e.rule.to_string(), "effect": e.effect });
    if let Some(agent) = &e.agent {
        rule["agent"] = json!(agent);
    }
    if let Some(source) = &e.source {
        rule["source"] = json!(source);
    }
    rule
}
