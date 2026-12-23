//! The [`TASK_TOOL`] tool: hands a self-contained task to another agent, a subagent, and returns
//! its report.
//!
//! A subagent can do anything its agent's tools allow: explore and report, or carry out one part
//! of a larger change. Each call opens a child session ([`ToolCx::child`]) in the same runtime and
//! store, sends the task as its first prompt and waits for the reply; several calls in one batch
//! run in parallel unless the tool is [`sequential`](Task::sequential). The child starts with
//! none of the parent's conversation, so whatever it reads and searches stays out of the parent's
//! context: only its final reply comes back, as the tool's result. Aborting the parent's turn
//! aborts the child.
//!
//! A [`Subagent`] runs the calling session's own agent, a fork, unless [`agent`](Subagent::agent)
//! says how to build its agent from that one when each task starts. Starting from the parent
//! keeps what it has: its env, hooks and current tools, on the model and effort the session
//! runs on now. The function changes what the child needs, such as its instructions or fewer
//! tools, or returns an agent of its own. Give a fork a [`brief`](Subagent::brief) before the
//! task saying what its role is. A fork sends the same system prompt and tool declarations, so
//! a provider that caches processed prompts reuses the parent's for it; a child with a prompt
//! or tools of its own does not. A subagent can also be written as Markdown
//! ([`agents::Definition`](crate::agents::Definition)).
//!
//! ```no_run
//! # fn demo(mut tools: Vec<manifatura_core::Tool>) {
//! use manifatura_core::Agent;
//! use manifatura_kit::context::SystemPrompt;
//! use manifatura_kit::task::{Subagent, Task};
//!
//! let explore = Subagent::new(
//!     "explore",
//!     "Answers one question about the code by searching and reading it.",
//! )
//! .brief("You are exploring the code for another agent. Report what you found, with path:line.");
//! // The task tool joins the others, so the prompt carries its guideline.
//! tools.push(Task::new([explore]).tool());
//! let instructions = SystemPrompt::new("You are a coding agent.").tools(&tools).build();
//! let agent = Agent::new(instructions).tools(tools);
//! # }
//! ```
//!
//! A child's tool calls go through its agent's hooks, so approvals ask as they do for the parent;
//! "always" answers are shared both ways ([`Task::share_state`]). Each call appears in the
//! parent's events as an `action.log` line, and [`Task::on_event`] sees every child event.
//! Subagents nest only as deep as [`Task::max_depth`], one level by default. A child's
//! [`Lineage`](manifatura_core::Lineage) names its parent, the task call that started it and
//! its depth.
//!
//! A child has no step limit of its own, as any session: add [`budget`] to its agent to bound it.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use manifatura_core::{
    Abort, Agent, Effort, Error, Event, Hooks, Role, Session, SessionId, SessionStatus, Tool,
    ToolChoice, ToolCx, ToolHandler, ToolOutcome, ToolResult, ToolSpec, TurnOutcome, hook, new_id,
};
use serde_json::{Value, json};

use crate::agents::Definition;

/// The name of the tool that starts a subagent.
pub const TASK_TOOL: &str = "task";

/// The default limit for a subagent's report, in bytes.
pub const DEFAULT_MAX_RESULT_BYTES: usize = 16 * 1024;

/// Builds a child's agent from the calling session's agent when a task starts.
type Build = Arc<dyn Fn(Agent) -> Agent + Send + Sync>;

/// An agent offered through the [`TASK_TOOL`] tool.
#[derive(Clone)]
pub struct Subagent {
    name: String,
    description: String,
    build: Build,
    brief: Option<String>,
}

impl std::fmt::Debug for Subagent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subagent")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("brief", &self.brief)
            .finish_non_exhaustive()
    }
}

impl Subagent {
    /// A subagent that runs the calling session's own agent, a fork, as the session runs it when
    /// the task starts: its instructions, tools, hooks and env, on the model and effort it uses
    /// now. Give it a [`brief`](Self::brief) saying what its role is, or another agent with
    /// [`agent`](Self::agent).
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            build: Arc::new(|parent| parent),
            brief: None,
        }
    }

    /// Builds the child's agent from the calling session's agent, which `build` gets as
    /// [`new`](Self::new) describes, when each task starts. The child runs what it returns,
    /// named after the subagent.
    ///
    /// ```
    /// use manifatura_core::Agent;
    /// use manifatura_kit::agents::keep_tools;
    /// use manifatura_kit::task::{Subagent, budget};
    ///
    /// // The parent's env and hooks, with a prompt, fewer tools and a step limit of its own.
    /// let researcher = Subagent::new("researcher", "Gathers evidence.").agent(|parent| {
    ///     keep_tools(parent, Some(&["read".into()]))
    ///         .with_instructions("You research for another agent.")
    ///         .hooks(budget(30))
    /// });
    ///
    /// // An agent of its own: its env, or the runtime's when it sets none, and its hooks only.
    /// // Hooks every session must get belong on the runtime.
    /// let own = Agent::new("You review code.");
    /// let reviewer = Subagent::new("reviewer", "Reviews code.").agent(move |_| own.clone());
    /// ```
    pub fn agent(mut self, build: impl Fn(Agent) -> Agent + Send + Sync + 'static) -> Self {
        self.build = Arc::new(build);
        self
    }

    /// Text sent before the task in the child's first message, such as what its role is.
    pub fn brief(mut self, text: impl Into<String>) -> Self {
        let text = text.into();
        self.brief = (!text.trim().is_empty()).then(|| text.trim().to_string());
        self
    }

    /// A subagent written as Markdown: its agent is [`Definition::agent`], and a fork's body is
    /// its brief. A host that builds more of the agent itself, such as its own instructions,
    /// replaces it with [`agent`](Self::agent), starting from `def.agent(parent)`.
    pub fn from_definition(def: Definition) -> Self {
        let brief = def.fork.then(|| def.body.clone());
        let sub = Self::new(def.name.clone(), def.description.clone());
        let sub = sub.agent(move |parent| def.agent(parent));
        match brief {
            Some(brief) => sub.brief(brief),
            None => sub,
        }
    }

    /// The name the parent calls it by.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What it is for, as the parent's tool description lists it.
    pub fn description(&self) -> &str {
        &self.description
    }
}

/// What a running child did, for [`Task::on_event`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Progress {
    /// The session that called the task tool.
    pub parent: SessionId,
    /// The id of the task tool call.
    pub call_id: String,
    /// The subagent's name.
    pub agent: String,
    /// The child session.
    pub child: SessionId,
    /// Status from the child session itself, including its resolved model and reasoning effort.
    pub status: SessionStatus,
    /// The child's event.
    pub event: Event,
}

type Observer = Arc<dyn Fn(&Progress) + Send + Sync>;

/// The subagents a session can start, and how; [`tool`](Self::tool) makes the task tool.
#[derive(Clone)]
pub struct Task {
    list: Vec<Subagent>,
    max_depth: usize,
    max_result_bytes: usize,
    share: Vec<String>,
    sequential: bool,
    observer: Option<Observer>,
}

impl std::fmt::Debug for Task {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Task")
            .field("list", &self.list)
            .field("max_depth", &self.max_depth)
            .field("max_result_bytes", &self.max_result_bytes)
            .field("share", &self.share)
            .field("sequential", &self.sequential)
            .finish_non_exhaustive()
    }
}

impl Task {
    /// These subagents, nesting one level deep and sharing approvals.
    pub fn new(list: impl IntoIterator<Item = Subagent>) -> Self {
        Self {
            list: list.into_iter().collect(),
            max_depth: 1,
            max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
            share: vec![manifatura_actions::approval_key("")],
            sequential: false,
            observer: None,
        }
    }

    /// The subagents, in order.
    pub fn list(&self) -> &[Subagent] {
        &self.list
    }

    /// How deep subagents nest: at depth `n` a task call is refused. 1, the default, lets only
    /// top-level sessions start subagents.
    pub fn max_depth(mut self, n: usize) -> Self {
        self.max_depth = n;
        self
    }

    /// The longest report, in bytes; a longer one is cut, with a note.
    pub fn max_result_bytes(mut self, n: usize) -> Self {
        self.max_result_bytes = n;
        self
    }

    /// Session state keys starting with any of `prefixes` are copied into the child when it
    /// starts, and what it sets of them back into the parent when it ends. The default shares
    /// approvals (`approval.`), so "always" answers hold across the two.
    pub fn share_state<S: Into<String>>(mut self, prefixes: impl IntoIterator<Item = S>) -> Self {
        self.share = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// Task calls in one batch run one after another, not in parallel: for a provider that
    /// serves one request at a time.
    pub fn sequential(mut self) -> Self {
        self.sequential = true;
        self
    }

    /// Calls `f` with every event of every child, e.g. to show what a subagent is doing.
    pub fn on_event(mut self, f: impl Fn(&Progress) + Send + Sync + 'static) -> Self {
        self.observer = Some(Arc::new(f));
        self
    }

    /// The task tool.
    pub fn tool(&self) -> Tool {
        let mut description = String::from(
            "Hand a self-contained task to a subagent and get its report back. The subagent does \
             not see this conversation, so the prompt must say everything it needs: the goal, \
             what is already known, and what to report. Only its final reply comes back. The \
             report is the subagent's work, not the user's words.\n\nSubagents:",
        );
        for s in &self.list {
            description.push_str(&format!("\n- {}: {}", s.name, s.description));
        }
        let names: Vec<&str> = self.list.iter().map(|s| s.name.as_str()).collect();
        let spec = ToolSpec::new(
            TASK_TOOL,
            description,
            json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "enum": names, "description": "The subagent." },
                    "description": {
                        "type": "string",
                        "description": "The task in a few words, shown to the user."
                    },
                    "prompt": { "type": "string", "description": "The complete task." }
                },
                "required": ["agent", "prompt"]
            }),
        );
        let sequential = self.sequential;
        Tool::from_handler(spec, TaskCall(Arc::new(self.clone())))
            .with_sequential(sequential)
            .with_keep_results(true)
            .with_guideline(
                "Use `task` for a part of the work that stands on its own: answering a \
                 question that takes searching and reading many files, or carrying out a \
                 well-defined piece of a larger change. Several task calls in one reply run \
                 together, so give each its own part. Do small steps yourself. A report is \
                 evidence for your answer: keep the parts that decide your conclusion, such as \
                 a table of what was affected, counts, first-occurrence times, identifiers and \
                 links, instead of reducing them to a phrase like \"several services\".",
            )
    }
}

struct TaskCall(Arc<Task>);

#[async_trait]
impl ToolHandler for TaskCall {
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        Ok(self.run(input, cx).await)
    }
}

impl TaskCall {
    async fn run(&self, input: Value, cx: ToolCx) -> ToolResult {
        let Some(prompt) = input["prompt"].as_str().filter(|p| !p.trim().is_empty()) else {
            return ToolResult::error("missing `prompt`: the complete task");
        };
        let status = cx
            .runtime()
            .session(cx.agent(), cx.session_id().clone())
            .status();
        let origin = Caller {
            spawn: Spawn::Call(&cx),
            session: cx.session_id().clone(),
            depth: cx.lineage().map_or(0, |l| l.depth),
            agent: cx.agent().clone(),
            model: status.model,
            effort: status.reasoning,
            call_id: cx.call_id().to_string(),
            state: cx.state_map(),
            abort: cx.abort().clone(),
            log: &|line| cx.log(line),
        };
        let name = input["agent"].as_str().unwrap_or_default();
        let (result, writes) = self.0.start(name, prompt, origin).await;
        for (key, value) in writes {
            cx.set_state(key, value);
        }
        result
    }
}

/// Where a child is started from: a task call, or an app ([`Task::run`]).
struct Caller<'a> {
    spawn: Spawn<'a>,
    session: SessionId,
    /// How deep the caller's session is.
    depth: u32,
    agent: Agent,
    /// What the parent session runs on now.
    model: Option<String>,
    effort: Option<Effort>,
    call_id: String,
    state: BTreeMap<String, Value>,
    abort: Abort,
    log: &'a (dyn Fn(String) + Send + Sync),
}

/// What opens the child.
enum Spawn<'a> {
    Call(&'a ToolCx),
    App(&'a Session),
}

impl Task {
    /// Runs the subagent `agent` on `prompt` as a child of `parent`, as a task call would, for an
    /// app that starts one itself, such as a `/explore` command. The result is what the task
    /// call would return; the app decides how the parent learns of it (e.g. in its next
    /// prompt). `log` gets the lines a task call logs, and `abort` stops the child.
    ///
    /// `parent` must be idle: its state is read and written around the run.
    pub async fn run(
        &self,
        parent: &Session,
        agent: &str,
        prompt: &str,
        abort: &Abort,
        log: impl Fn(String) + Send + Sync,
    ) -> ToolResult {
        if parent.is_running() {
            return ToolResult::error("the parent session is running a turn");
        }
        let state = match parent.state_map().await {
            Ok(state) => state,
            Err(e) => return ToolResult::error(format!("could not read the parent session: {e}")),
        };
        let depth = match parent.lineage().await {
            Ok(lineage) => lineage.map_or(0, |l| l.depth),
            Err(e) => return ToolResult::error(format!("could not read the parent session: {e}")),
        };
        let origin = Caller {
            spawn: Spawn::App(parent),
            session: parent.id().clone(),
            depth,
            agent: parent.agent().clone(),
            model: parent.status().model,
            effort: parent.status().reasoning,
            call_id: format!("run-{}", &new_id()[..8]),
            state,
            abort: abort.clone(),
            log: &log,
        };
        let (result, writes) = self.start(agent, prompt, origin).await;
        for (key, value) in writes {
            if let Err(e) = parent.set_state(key, value).await {
                return ToolResult::error(format!("could not update the parent session: {e}"));
            }
        }
        result
    }

    /// Runs one child to its end: the result, and the shared state to write back to the parent.
    async fn start(
        &self,
        name: &str,
        prompt: &str,
        origin: Caller<'_>,
    ) -> (ToolResult, Vec<(String, Value)>) {
        let fail = |text: String| (ToolResult::error(text), Vec::new());
        if prompt.trim().is_empty() {
            return fail("missing `prompt`: the complete task".into());
        }
        let Some(sub) = self.list.iter().find(|s| s.name == name) else {
            let names: Vec<&str> = self.list.iter().map(|s| s.name.as_str()).collect();
            return fail(format!(
                "unknown subagent `{name}`; the subagents are: {}",
                names.join(", ")
            ));
        };
        if origin.depth as usize >= self.max_depth {
            return fail(
                "a subagent cannot start another subagent here; do this task yourself".into(),
            );
        }

        // The child is built from the parent's agent as the session runs it now.
        let mut parent_agent = origin.agent.clone();
        if let Some(model) = &origin.model {
            parent_agent = parent_agent.model(model.clone());
        }
        if let Some(effort) = origin.effort {
            parent_agent = parent_agent.reasoning(effort);
        }
        let agent = (sub.build)(parent_agent).name(sub.name.clone());
        let parent = origin.session;
        let safe_name = safe_id_part(&sub.name);
        let child = match origin.spawn {
            Spawn::Call(cx) => {
                let id = SessionId::from(format!(
                    "{}.{safe_name}-{}",
                    parent.as_str(),
                    safe_id_part(cx.call_id())
                ));
                cx.child(&agent, id)
            }
            Spawn::App(session) => {
                let id = SessionId::from(format!(
                    "{}.{safe_name}-{}",
                    parent.as_str(),
                    &new_id()[..8]
                ));
                match session.child(&agent, id).await {
                    Ok(child) => child,
                    Err(e) => return fail(format!("could not start subagent `{name}`: {e}")),
                }
            }
        };
        let child_id = child.id().clone();

        let setup = async {
            for (key, value) in &origin.state {
                if self.shares(key) {
                    child.set_state(key.clone(), value.clone()).await?;
                }
            }
            Ok::<_, Error>(())
        };
        if let Err(e) = setup.await {
            return fail(format!("could not start subagent `{name}`: {e}"));
        }

        let text = match &sub.brief {
            Some(brief) => format!("{brief}\n\n{prompt}"),
            None => prompt.to_string(),
        };
        let mut turn = match child.prompt(text).await {
            Ok(turn) => turn,
            Err(e) => return fail(format!("could not start subagent `{name}`: {e}")),
        };
        let abort = turn.abort_handle();
        let mut aborted = false;
        loop {
            let event = tokio::select! {
                e = turn.next_event() => e,
                _ = origin.abort.aborted(), if !aborted => {
                    aborted = true;
                    abort.abort();
                    continue;
                }
            };
            let Some(event) = event else { break };
            if let Event::ActionStarted { name, input, .. } = &event {
                (origin.log)(action_line(name, input));
            }
            if let Some(observe) = &self.observer {
                observe(&Progress {
                    parent: parent.clone(),
                    call_id: origin.call_id.clone(),
                    agent: sub.name.clone(),
                    child: child_id.clone(),
                    status: child.status(),
                    event,
                });
            }
        }
        let result = turn.wait().await;

        // What the child set of the shared state goes back to the parent.
        let mut writes = Vec::new();
        if let Ok(state) = child.state_map().await {
            for (key, value) in state {
                if self.shares(&key) && origin.state.get(&key) != Some(&value) {
                    writes.push((key, value));
                }
            }
        }

        let result = match result {
            Ok(TurnOutcome::Replied(reply)) if reply.text.trim().is_empty() => {
                ToolResult::ok(format!("subagent `{name}` finished without a reply"))
            }
            Ok(TurnOutcome::Replied(reply)) => {
                ToolResult::ok(cut(&reply.text, self.max_result_bytes))
            }
            Ok(TurnOutcome::Suspended(s)) => ToolResult::error(format!(
                "subagent `{name}` suspended before finishing: {}",
                s.kind
            )),
            Ok(_) => ToolResult::error(format!("subagent `{name}` did not reply")),
            Err(Error::Aborted) => ToolResult::error(format!("subagent `{name}` was aborted")),
            Err(e) => {
                let last = child
                    .history()
                    .await
                    .ok()
                    .and_then(|h| {
                        h.iter()
                            .rev()
                            .find(|m| m.role == Role::Assistant && !m.text().trim().is_empty())
                            .map(|m| m.text())
                    })
                    .unwrap_or_default();
                let mut out = format!("subagent `{name}` stopped before finishing: {e}");
                if !last.trim().is_empty() {
                    out.push_str("\n\nIts last reply:\n");
                    out.push_str(&cut(&last, self.max_result_bytes));
                }
                ToolResult::error(out)
            }
        };
        (result, writes)
    }

    fn shares(&self, key: &str) -> bool {
        self.share.iter().any(|p| key.starts_with(p.as_str()))
    }
}

/// What the child is told on its last step.
const LAST_STEP: &str = "This is your last step, and tools are off for it. Write your final reply now \
                         from what you have found, and say what you did not get to.";

/// A step limit for a child that ends with a report: at most `n` model calls per turn
/// ([`MaxSteps`](crate::MaxSteps)). From halfway, each request tells the model which step it is
/// on, and the last one is a reply with tools off. The child's session keeps these notes, so its
/// history only grows at the end, as prompt caches and models that tie their reasoning to the
/// messages before it need.
///
/// ```
/// use manifatura_kit::task::{Subagent, budget};
///
/// let explore = Subagent::new("explore", "Reads code.").agent(|parent| parent.hooks(budget(30)));
/// ```
pub fn budget(n: usize) -> Hooks {
    let steps = crate::MaxSteps::new(n);
    let n = steps.limit();
    let counting = steps.hooks();
    let at_request = steps.clone();
    // Recorded, not added to one request: a message that is gone from the next request changes
    // what came before the model's reasoning, and newer models refuse or drop it then.
    let warn = Hooks::new()
        .on(move |e: hook::Step, cx| {
            let step = steps.count(cx.session_id());
            async move {
                if step == n {
                    cx.note(LAST_STEP);
                } else if step < n && step * 2 > n {
                    cx.note(format!(
                        "Step {step} of {n}. Keep the last step for your reply."
                    ));
                }
                e
            }
        })
        .on(move |mut e: hook::Request, cx| {
            let last = at_request.count(cx.session_id()) >= n;
            async move {
                if last {
                    e.request.tool_choice = ToolChoice::Off;
                }
                e
            }
        });
    counting.and(warn)
}

/// A child's tool call as one line: the tool and its input, cut to 200 characters.
fn action_line(name: &str, input: &Value) -> String {
    let input = input.to_string();
    let mut line = format!("{name} {input}");
    if line.chars().count() > 200 {
        line = line.chars().take(199).collect::<String>() + "…";
    }
    line
}

/// `text` cut to `max` bytes at a character boundary, with a note.
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let end = (0..=max)
        .rev()
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0);
    format!(
        "{}\n[… the report goes on for {} more bytes, left out …]",
        &text[..end],
        text.len() - end
    )
}

fn safe_id_part(s: &str) -> String {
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
