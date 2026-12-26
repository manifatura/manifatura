//! Asking someone about an action the rules leave open: [`Question`], [`Approver`].

use std::future::Future;
use std::ops::ControlFlow;
use std::sync::Arc;

use async_trait::async_trait;
use manifatura_core::{HookCx, HookEvent, Hooks, ToolCall};
use serde_json::Value;

use crate::approvals::record;
use crate::{Action, Answer, Approvals, Authorization, CallKey, Journal, JournalError, Request};

type Remember = Arc<dyn Fn(&Answer, &HookCx) + Send + Sync>;

/// What an [`Authorize`](crate::Authorize) hook wants answered before an action happens
/// ([`Authorization::ask`]). The hook says what to ask; [`Actions`](crate::Actions) asks it.
#[derive(Clone)]
#[non_exhaustive]
pub struct Question {
    /// Which approval it is. Questions of one kind about an action are asked as one; each kind
    /// needs its own answer.
    ///
    /// An answer kept while the call waited, or from before a crash, holds for the question it
    /// was given to: the same kind, [`scope`](Request::scope) and [`reason`](Request::reason).
    /// So a rule should give the same ones each time it asks the same thing.
    pub kind: String,
    /// What to show.
    pub request: Request,
    remember: Option<Remember>,
}

impl Question {
    /// Asks `request`, as an `approval`.
    pub fn new(request: Request) -> Self {
        Self {
            kind: "approval".into(),
            request,
            remember: None,
        }
    }

    /// Asks for an approval of its own.
    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }

    /// Runs `f` on the answer, to keep what it grants.
    pub fn remember(mut self, f: impl Fn(&Answer, &HookCx) + Send + Sync + 'static) -> Self {
        self.remember = Some(Arc::new(f));
        self
    }

    /// Hands the answer to whoever asked.
    pub fn answered(&self, answer: &Answer, cx: &HookCx) {
        if let Some(f) = &self.remember {
            f(answer, cx);
        }
    }
}

impl std::fmt::Debug for Question {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Question")
            .field("kind", &self.kind)
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Question {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.request == other.request
    }
}

/// What came of asking.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Asked {
    /// The answers, in the questions' order; it may stop at a denial.
    Answered(Vec<Answer>),
    /// They come later: the call and its turn are suspended.
    Suspend {
        /// What it waits for.
        kind: String,
        /// What answering needs.
        data: Value,
    },
}

/// Who answers the questions the rules raise: a person at a prompt ([`Approvals`]), a
/// callback, or whoever answers a wait kept in storage.
#[async_trait]
pub trait Approver: Send + Sync + 'static {
    /// Asks `questions` about `action`, one of each kind.
    async fn ask(&self, action: &Action, questions: &[Question], cx: &HookCx) -> Asked;
}

#[async_trait]
impl Approver for Approvals {
    async fn ask(&self, _: &Action, questions: &[Question], _: &HookCx) -> Asked {
        one_by_one(questions, |r| Approvals::ask(self, r)).await
    }
}

pub(crate) struct Callback<F>(pub(crate) F);

#[async_trait]
impl<F, Fut> Approver for Callback<F>
where
    F: Fn(Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Answer> + Send + 'static,
{
    async fn ask(&self, _: &Action, questions: &[Question], _: &HookCx) -> Asked {
        one_by_one(questions, &self.0).await
    }
}

async fn one_by_one<Fut: Future<Output = Answer>>(
    questions: &[Question],
    ask: impl Fn(Request) -> Fut,
) -> Asked {
    let mut answers = Vec::new();
    for q in questions {
        let answer = ask(q.request.clone()).await;
        let refused = !answer.allows();
        answers.push(answer);
        if refused {
            break;
        }
    }
    Asked::Answered(answers)
}

/// The event `Actions`' own hook answers: a hook, so waiting for a person isn't counted in a
/// call's run time, and answers are kept as any hook keeps state.
pub(crate) struct Asking {
    pub(crate) action: Action,
    pub(crate) questions: Vec<Question>,
}

impl HookEvent for Asking {
    type Out = Authorization;
    fn next(out: Authorization, _: Option<Self>) -> ControlFlow<Authorization, Self> {
        ControlFlow::Break(out)
    }
    fn finish(self) -> Authorization {
        nobody(&self.action)
    }
}

/// Nobody to ask: a call waits, visibly; a tool, which can't, is refused.
fn nobody(action: &Action) -> Authorization {
    match action.is_call() {
        true => Authorization::Suspend {
            kind: "no_approver".into(),
            data: serde_json::json!({ "action": action.name }),
        },
        false => Authorization::Deny("it needs approval, and there is nobody to ask".into()),
    }
}

/// `questions`, those of one kind together.
fn by_kind(questions: Vec<Question>) -> Vec<Vec<Question>> {
    let mut groups: Vec<Vec<Question>> = Vec::new();
    for q in questions {
        match groups.iter_mut().find(|g| g[0].kind == q.kind) {
            Some(g) => g.push(q),
            None => groups.push(vec![q]),
        }
    }
    groups
}

/// One question for each of `groups`. Asked together, they offer nothing to keep: what is
/// shown is one rule's scope, and an answer must not grant more than was shown.
fn merged(groups: &[Vec<Question>]) -> Vec<Question> {
    let one = |g: &Vec<Question>| {
        let mut q = g[0].clone();
        if g.len() > 1 {
            q.request.grants.clear();
            q.request.places.clear();
            let reasons = g.iter().filter_map(|q| q.request.reason.as_deref());
            let reasons: Vec<&str> = reasons.collect();
            q.request.reason = (!reasons.is_empty()).then(|| reasons.join("; "));
        }
        q
    };
    groups.iter().map(one).collect()
}

/// What is asked of a person when rules ask `questions`: one question of each kind.
pub(crate) fn as_shown(questions: &[Question]) -> Vec<Question> {
    merged(&by_kind(questions.to_vec()))
}

/// The answers `journal` has to `questions` about `action`, when it is a call.
async fn kept(
    journal: &dyn Journal,
    action: &Action,
    questions: &[Question],
    cx: &HookCx,
) -> Result<Vec<Option<Answer>>, JournalError> {
    let (Some(id), Some(batch)) = (&action.call_id, cx.last_message_entry()) else {
        return Ok(vec![None; questions.len()]);
    };
    let key = CallKey::new(cx.session_id().clone(), batch, id.clone());
    let call = ToolCall {
        id: id.clone(),
        name: action.name.clone(),
        input: action.input.clone(),
    };
    let mut answers = Vec::new();
    for q in questions {
        answers.push(journal.answer(&key, &call, q).await?);
    }
    Ok(answers)
}

pub(crate) fn asking(approver: Option<Arc<dyn Approver>>, journal: Arc<dyn Journal>) -> Hooks {
    Hooks::new().on(move |e: Asking, cx: HookCx| {
        let (approver, journal) = (approver.clone(), journal.clone());
        async move {
            let groups = by_kind(e.questions);
            let shown = merged(&groups);
            // What was answered while the turn was suspended isn't asked again, whoever answers
            // now.
            let mut answers = match kept(journal.as_ref(), &e.action, &shown, &cx).await {
                Ok(answers) => answers,
                Err(e) => {
                    return Authorization::Suspend {
                        kind: "journal".into(),
                        data: serde_json::json!({ "error": e.to_string() }),
                    };
                }
            };
            let left: Vec<Question> = shown
                .iter()
                .zip(&answers)
                .filter(|(_, a)| a.is_none())
                .map(|(q, _)| q.clone())
                .collect();
            if !left.is_empty() {
                let Some(approver) = approver else {
                    return nobody(&e.action);
                };
                match approver.ask(&e.action, &left, &cx).await {
                    Asked::Suspend { kind, data } => return Authorization::Suspend { kind, data },
                    Asked::Answered(new) => {
                        let open = answers.iter_mut().filter(|a| a.is_none());
                        for (slot, answer) in open.zip(new) {
                            *slot = Some(answer);
                        }
                    }
                }
            }
            let mut refused = None;
            let mut unanswered = false;
            for (group, answer) in groups.iter().zip(&answers) {
                let Some(answer) = answer else {
                    unanswered = true;
                    continue;
                };
                record(&cx, &e.action, answer);
                for (i, q) in group.iter().enumerate() {
                    // "Always" holds for the rule whose scope was shown.
                    match (i, answer) {
                        (0, _) | (_, Answer::Deny(_)) => q.answered(answer, &cx),
                        _ => q.answered(&Answer::Allow, &cx),
                    }
                }
                if let Answer::Deny(reason) = answer {
                    refused.get_or_insert_with(|| reason.clone().unwrap_or_default());
                }
            }
            match refused {
                Some(reason) => Authorization::Deny(reason),
                // Fewer answers than questions, and none a denial: not all were allowed.
                None if unanswered => nobody(&e.action),
                None => Authorization::Allow,
            }
        }
    })
}
