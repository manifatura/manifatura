//! Programs as hooks: a user names a command, it runs on an event with the event as JSON on its
//! standard input, and answers with JSON on its standard output. The contract is the Agent
//! Plugins specification's portable hooks (§7.3), which Codex and Copilot also read.
//!
//! | Event | The hook it becomes | What the command can do |
//! | --- | --- | --- |
//! | [`HookPoint::SessionStart`] | [`hook::SessionStart`] | add context |
//! | [`HookPoint::UserPromptSubmit`] | [`hook::Input`], for prompts and steers | refuse the prompt (`deny`), add context |
//! | [`HookPoint::PreToolUse`] | [`Authorize`], for tool calls | refuse the call (`deny`), add context; `allow` only means no objection |
//! | [`HookPoint::PostToolUse`] | [`hook::ToolResult`] | add context |
//! | [`HookPoint::Stop`] | [`hook::TurnEnd`] | keep the turn going (`continue`, with `reason` as the next message) |
//!
//! A command answers:
//!
//! - exit 0 and nothing on standard output: no opinion;
//! - exit 0 and a JSON object: `decision` (`allow`, `deny` or `continue`), `reason`,
//!   `additional_context`;
//! - anything else is a failure, never a decision: another exit code, running past
//!   [`Limits::timeout`], output past [`Limits::output`], output that isn't a JSON object, or a
//!   decision its event doesn't take. Its [`OnFailure`] says what a failure does.
//!
//! Context reaches the model as a note ([`HookCx::note`]). A command can't change a tool's
//! input or result; a closure can.
//!
//! `SessionStart` commands run once per new session, a fork included: not when a session is
//! resumed, and not in a session another one started, such as a subagent's. What they add is
//! kept in the session's state and added again after each compaction, without running them.
//!
//! The commands of one [`CommandHooks`] that match an event run at once, and their answers
//! don't depend on the order they finish in: any `deny` refuses, contexts are added in the
//! order the hooks were given, and `continue` reasons are joined. Each run is kept as a custom
//! record of kind [`RECORD_KIND`].
//!
//! Every limit is the app's: manifatura has no default timeout, output size or failure rule.
//! Nothing bounds how often a `Stop` hook keeps a turn going; a step limit
//! ([`max_steps`](crate::max_steps)) does.
//!
//! ```
//! use std::time::Duration;
//! use manifatura_core::Agent;
//! use manifatura_kit::command::{CommandHook, CommandHooks, HookEnv, HookPoint, Limits, OnFailure};
//!
//! let check = CommandHook::new(
//!     HookPoint::PreToolUse,
//!     ["/usr/local/bin/check-push"],
//!     Limits::new(Duration::from_secs(10), 64 * 1024),
//!     OnFailure::Block,
//! )
//! .matching(|a| a.name == "exec_command");
//! let hooks = CommandHooks::new([check], HookEnv::Session, |a| {
//!     (a.name == "exec_command").then(|| "shell".to_string())
//! })
//! .unwrap();
//! let agent = Agent::new("You help.").hooks(hooks.hooks());
//! ```

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::{join_all, try_join};
use manifatura_actions::{Action, Authorization, Authorize, tool_alias};
use manifatura_core::hook::{InputKind, Next};
use manifatura_core::{Env, HookCx, Hooks, SessionId, SpawnSpec, Spawned, hook};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// The kind of the custom record each run of a command is kept as: its event, argv, what it
/// decided or why it failed, and how long it took.
pub const RECORD_KIND: &str = "command_hook";

/// Where a command runs: the events of the Agent Plugins portable hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HookPoint {
    /// A new session began. Not a resumed one, nor one another session started.
    SessionStart,
    /// A person's prompt or steer, before it is recorded.
    UserPromptSubmit,
    /// A tool call, before it runs.
    PreToolUse,
    /// A tool call's result, before the model reads it.
    PostToolUse,
    /// The model finished the turn.
    Stop,
}

impl HookPoint {
    /// Its name in the contract, as `hook_event_name` gives it.
    pub fn name(self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::Stop => "Stop",
        }
    }

    /// The event named `name` in the contract.
    pub fn from_name(name: &str) -> Option<Self> {
        [
            Self::SessionStart,
            Self::UserPromptSubmit,
            Self::PreToolUse,
            Self::PostToolUse,
            Self::Stop,
        ]
        .into_iter()
        .find(|p| p.name() == name)
    }

    /// Whether it has something to refuse, so [`OnFailure::Block`] means something.
    fn refuses(self) -> bool {
        matches!(self, Self::UserPromptSubmit | Self::PreToolUse)
    }

    /// Whether it is about a tool call, so a matcher applies.
    fn is_tool(self) -> bool {
        matches!(self, Self::PreToolUse | Self::PostToolUse)
    }

    /// Whether it takes `decision`.
    fn takes(self, decision: Decision) -> bool {
        match decision {
            Decision::Allow => true,
            Decision::Deny => self.refuses(),
            Decision::Continue => self == Self::Stop,
        }
    }
}

/// How long a command may run and how much it may say. Both are required.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
    /// Past it, the command is stopped and counted a failure.
    pub timeout: Duration,
    /// Bytes it may write to standard output, and to standard error; more is a failure.
    pub output: usize,
}

impl Limits {
    /// At most `timeout` and `output` bytes.
    pub fn new(timeout: Duration, output: usize) -> Self {
        Self { timeout, output }
    }
}

/// What a command's failure does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnFailure {
    /// As if it had no opinion.
    Ignore,
    /// Refuse: a `PreToolUse` command denies the call, a `UserPromptSubmit` one drops the
    /// prompt. Only on those events.
    Block,
}

type Matcher = Arc<dyn Fn(&Action) -> bool + Send + Sync>;

/// A program run on an event.
#[derive(Clone)]
#[non_exhaustive]
pub struct CommandHook {
    /// The event it runs on.
    pub event: HookPoint,
    /// What to run, as is: no shell unless the program is one.
    pub argv: Vec<String>,
    /// Variables added to the environment its env gives commands.
    pub env: Vec<(String, String)>,
    /// How long it may run and how much it may say.
    pub limits: Limits,
    /// What its failure does.
    pub on_failure: OnFailure,
    matches: Option<Matcher>,
}

impl fmt::Debug for CommandHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandHook")
            .field("event", &self.event)
            .field("argv", &self.argv)
            .field("limits", &self.limits)
            .field("on_failure", &self.on_failure)
            .field("matching", &self.matches.is_some())
            .finish_non_exhaustive()
    }
}

impl CommandHook {
    /// Runs `argv` on `event`, within `limits`, doing what `on_failure` says when it fails.
    /// On a tool event it runs for every call, unless [`matching`](Self::matching) says which.
    pub fn new<S: Into<String>>(
        event: HookPoint,
        argv: impl IntoIterator<Item = S>,
        limits: Limits,
        on_failure: OnFailure,
    ) -> Self {
        Self {
            event,
            argv: argv.into_iter().map(Into::into).collect(),
            env: Vec::new(),
            limits,
            on_failure,
            matches: None,
        }
    }

    /// Adds `name=value` to its environment.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }

    /// Runs it only for the tool calls `f` accepts, as the [`Action`] each runs as. Only on
    /// `PreToolUse` and `PostToolUse`.
    pub fn matching(mut self, f: impl Fn(&Action) -> bool + Send + Sync + 'static) -> Self {
        self.matches = Some(Arc::new(f));
        self
    }

    /// A hash of its definition and of each file its argv names, as this process sees them:
    /// editing the script a hook runs changes it. For an app keeping which hooks a person
    /// trusts.
    pub fn digest(&self) -> String {
        let mut h = Sha256::new();
        let mut part = |bytes: &[u8]| {
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(bytes);
        };
        part(self.event.name().as_bytes());
        for a in &self.argv {
            part(a.as_bytes());
        }
        for (k, v) in &self.env {
            part(k.as_bytes());
            part(v.as_bytes());
        }
        part(&self.limits.timeout.as_millis().to_le_bytes());
        part(&(self.limits.output as u64).to_le_bytes());
        part(format!("{:?}", self.on_failure).as_bytes());
        part(&[u8::from(self.matches.is_some())]);
        for a in &self.argv {
            if let Ok(bytes) = std::fs::read(Path::new(a)) {
                part(a.as_bytes());
                part(&bytes);
            }
        }
        h.finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    }
}

/// Why a [`CommandHooks`] can't be built.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidHook {
    /// Its argv is empty.
    EmptyArgv {
        /// The event.
        event: HookPoint,
    },
    /// [`OnFailure::Block`] on an event with nothing to refuse.
    BlockWithNothingToRefuse {
        /// The event.
        event: HookPoint,
        /// Its argv.
        argv: Vec<String>,
    },
    /// A matcher on an event that isn't about a tool call.
    MatcherOnNonToolEvent {
        /// The event.
        event: HookPoint,
        /// Its argv.
        argv: Vec<String>,
    },
}

impl fmt::Display for InvalidHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyArgv { event } => write!(f, "a {} hook has no command", event.name()),
            Self::BlockWithNothingToRefuse { event, argv } => write!(
                f,
                "{} hook {argv:?}: on_failure \"block\" only applies to UserPromptSubmit and PreToolUse",
                event.name()
            ),
            Self::MatcherOnNonToolEvent { event, argv } => write!(
                f,
                "{} hook {argv:?}: a matcher only applies to PreToolUse and PostToolUse",
                event.name()
            ),
        }
    }
}

impl std::error::Error for InvalidHook {}

/// Where commands run.
#[derive(Clone)]
#[non_exhaustive]
pub enum HookEnv {
    /// The session's env ([`HookCx::env`]), with its sandbox.
    Session,
    /// An env of the app's, such as a sandbox set up for hooks alone.
    Given(Arc<dyn Env>),
}

impl fmt::Debug for HookEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session => f.write_str("Session"),
            Self::Given(env) => write!(f, "Given({})", env.describe()),
        }
    }
}

type Profile = Arc<dyn Fn(&Action) -> Option<String> + Send + Sync>;

/// Commands as hooks; see the [module](self).
#[derive(Clone)]
pub struct CommandHooks {
    commands: Arc<Vec<CommandHook>>,
    env: HookEnv,
    profile: Profile,
    /// Whether each session's turn is going on from a `Stop` hook's `continue`.
    continuing: Arc<Mutex<HashMap<SessionId, bool>>>,
}

impl fmt::Debug for CommandHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandHooks")
            .field("commands", &self.commands)
            .field("env", &self.env)
            .finish_non_exhaustive()
    }
}

impl CommandHooks {
    /// `commands`, each run where `env` says. `profile` gives a tool call's `tool_profile`
    /// (`shell`, `file.read`, `file.modify`, `web.fetch`, `web.search` or `mcp`), which only
    /// the app knows for its tools; `None` leaves it out.
    pub fn new(
        commands: impl IntoIterator<Item = CommandHook>,
        env: HookEnv,
        profile: impl Fn(&Action) -> Option<String> + Send + Sync + 'static,
    ) -> Result<Self, InvalidHook> {
        let commands: Vec<CommandHook> = commands.into_iter().collect();
        for c in &commands {
            if c.argv.is_empty() {
                return Err(InvalidHook::EmptyArgv { event: c.event });
            }
            if c.on_failure == OnFailure::Block && !c.event.refuses() {
                return Err(InvalidHook::BlockWithNothingToRefuse {
                    event: c.event,
                    argv: c.argv.clone(),
                });
            }
            if c.matches.is_some() && !c.event.is_tool() {
                return Err(InvalidHook::MatcherOnNonToolEvent {
                    event: c.event,
                    argv: c.argv.clone(),
                });
            }
        }
        Ok(Self {
            commands: Arc::new(commands),
            env,
            profile: Arc::new(profile),
            continuing: Arc::default(),
        })
    }

    /// The commands.
    pub fn commands(&self) -> &[CommandHook] {
        &self.commands
    }

    /// The hooks running the commands, one per event that has any.
    pub fn hooks(&self) -> Hooks {
        let has = |p: HookPoint| self.commands.iter().any(|c| c.event == p);
        let mut hooks = Hooks::new();
        if has(HookPoint::SessionStart) {
            let this = self.clone();
            let key = self.started_key();
            let kept = key.clone();
            hooks.add(move |e: hook::SessionStart, cx: HookCx| {
                let (this, key) = (this.clone(), key.clone());
                async move {
                    // A fork has entries, and its parent's state, but an id of its own.
                    let new = !e.resumed
                        || cx
                            .state::<Started>(&key)
                            .is_some_and(|s| s.session != *cx.session_id());
                    if !new || cx.lineage().is_some() {
                        return;
                    }
                    let base = this.payload(HookPoint::SessionStart, &cx);
                    let answer = this.run(HookPoint::SessionStart, None, base, &cx).await;
                    cx.set_state(
                        key,
                        Started {
                            session: cx.session_id().clone(),
                            contexts: answer.contexts,
                        },
                    );
                }
            });
            hooks.add(move |_: hook::Compacted, cx: HookCx| {
                if cx.lineage().is_none()
                    && let Some(started) = cx.state::<Started>(&kept)
                {
                    for text in started.contexts {
                        cx.note(text);
                    }
                }
                async {}
            });
        }
        if has(HookPoint::UserPromptSubmit) || has(HookPoint::Stop) {
            let this = self.clone();
            hooks.add(move |e: hook::Input, cx: HookCx| {
                let this = this.clone();
                async move {
                    this.continuing
                        .lock()
                        .unwrap()
                        .insert(cx.session_id().clone(), e.kind == InputKind::Continuation);
                    if !matches!(e.kind, InputKind::Prompt | InputKind::Steer)
                        || !this
                            .commands
                            .iter()
                            .any(|c| c.event == HookPoint::UserPromptSubmit)
                    {
                        return Some(e);
                    }
                    let mut payload = this.payload(HookPoint::UserPromptSubmit, &cx);
                    payload["prompt"] = json!(e.text);
                    let answer = this
                        .run(HookPoint::UserPromptSubmit, None, payload, &cx)
                        .await;
                    (!answer.denied).then_some(e)
                }
            });
        }
        if has(HookPoint::PreToolUse) {
            let this = self.clone();
            hooks.add(move |e: Authorize, cx: HookCx| {
                let this = this.clone();
                async move {
                    let Some(call_id) = e.action.call_id.clone() else {
                        return Authorization::Allow;
                    };
                    let payload =
                        this.tool_payload(HookPoint::PreToolUse, &cx, &e.action, &call_id);
                    let answer = this
                        .run(HookPoint::PreToolUse, Some(&e.action), payload, &cx)
                        .await;
                    if answer.denied {
                        Authorization::Deny(answer.reasons.join("; "))
                    } else {
                        Authorization::Allow
                    }
                }
            });
        }
        if has(HookPoint::PostToolUse) {
            let this = self.clone();
            hooks.add(move |e: hook::ToolResult, cx: HookCx| {
                let this = this.clone();
                async move {
                    let mut action = Action::from(&e.call);
                    action.alias = cx.tool(&e.call.name).and_then(tool_alias);
                    let mut payload =
                        this.tool_payload(HookPoint::PostToolUse, &cx, &action, &e.call.id);
                    payload["tool_result"] = match &e.result {
                        Ok(r) => json!({ "output": r.output, "is_error": r.is_error }),
                        Err(f) => json!({ "failure": f }),
                    };
                    this.run(HookPoint::PostToolUse, Some(&action), payload, &cx)
                        .await;
                    e
                }
            });
        }
        if has(HookPoint::Stop) {
            let this = self.clone();
            hooks.add(move |_: hook::TurnEnd, cx: HookCx| {
                let this = this.clone();
                async move {
                    let mut payload = this.payload(HookPoint::Stop, &cx);
                    let continuing = this
                        .continuing
                        .lock()
                        .unwrap()
                        .get(cx.session_id())
                        .copied()
                        .unwrap_or(false);
                    payload["continuation_active"] = json!(continuing);
                    let answer = this.run(HookPoint::Stop, None, payload, &cx).await;
                    if answer.continues.is_empty() {
                        Next::Done
                    } else {
                        Next::Continue(answer.continues.join("\n\n"))
                    }
                }
            });
        }
        hooks
    }

    /// The state key of what this bundle's `SessionStart` commands added: its own, since an
    /// app can have several bundles.
    fn started_key(&self) -> String {
        let mut h = Sha256::new();
        let mut part = |bytes: &[u8]| {
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(bytes);
        };
        part(format!("{:?}", self.env).as_bytes());
        for c in self.commands.iter() {
            if c.event == HookPoint::SessionStart {
                part(&(c.argv.len() as u64).to_le_bytes());
                for a in &c.argv {
                    part(a.as_bytes());
                }
            }
        }
        let hash: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        format!("{RECORD_KIND}.started.{hash}")
    }

    fn env(&self, cx: &HookCx) -> Arc<dyn Env> {
        match &self.env {
            HookEnv::Session => cx.env().clone(),
            HookEnv::Given(env) => env.clone(),
        }
    }

    fn payload(&self, point: HookPoint, cx: &HookCx) -> Value {
        json!({
            "hook_event_name": point.name(),
            "session_id": cx.session_id().to_string(),
            "cwd": self.env(cx).cwd().display().to_string(),
        })
    }

    fn tool_payload(&self, point: HookPoint, cx: &HookCx, action: &Action, call_id: &str) -> Value {
        let mut payload = self.payload(point, cx);
        payload["tool_use_id"] = json!(call_id);
        payload["tool_name"] = json!(action.name);
        payload["tool_input"] = action.input.clone();
        if let Some(profile) = (self.profile)(action) {
            payload["tool_profile"] = json!(profile);
        }
        payload
    }

    /// Runs the commands on `point` that match `action`, at once, and merges what they said.
    async fn run(
        &self,
        point: HookPoint,
        action: Option<&Action>,
        payload: Value,
        cx: &HookCx,
    ) -> Merged {
        let env = self.env(cx);
        let input = serde_json::to_vec(&payload).expect("a JSON value serializes");
        let commands: Vec<&CommandHook> = self
            .commands
            .iter()
            .filter(|c| c.event == point)
            .filter(|c| match (&c.matches, action) {
                (Some(m), Some(a)) => m(a),
                _ => true,
            })
            .collect();
        let runs = join_all(commands.iter().map(|c| {
            let (env, input) = (env.clone(), input.clone());
            async move {
                let started = Instant::now();
                let ran = tokio::select! {
                    r = run_one(c, env.as_ref(), input) => r,
                    _ = cx.abort().aborted() => Err("the turn was aborted".to_string()),
                };
                (ran, started.elapsed())
            }
        }))
        .await;

        let mut merged = Merged::default();
        for (c, (ran, took)) in commands.iter().zip(runs) {
            let said = ran.and_then(|out| parse(point, &out));
            let record = match &said {
                Ok(s) => json!({
                    "decision": s.decision.map(Decision::name),
                    "reason": s.reason,
                }),
                Err(failure) => json!({ "failure": failure }),
            };
            cx.custom(
                RECORD_KIND,
                json!({
                    "event": point.name(),
                    "argv": c.argv,
                    "ms": took.as_millis() as u64,
                    "said": record,
                }),
            );
            match said {
                Ok(s) => {
                    if let Some(text) = s.context.filter(|t| !t.is_empty()) {
                        cx.note(text.clone());
                        merged.contexts.push(text);
                    }
                    match s.decision {
                        Some(Decision::Deny) => {
                            merged.denied = true;
                            merged.reasons.push(
                                s.reason
                                    .unwrap_or_else(|| format!("refused by {}", c.argv[0])),
                            );
                        }
                        Some(Decision::Continue) => merged.continues.extend(s.reason),
                        Some(Decision::Allow) | None => {}
                    }
                }
                Err(failure) if c.on_failure == OnFailure::Block => {
                    merged.denied = true;
                    merged
                        .reasons
                        .push(format!("hook {} failed: {failure}", c.argv[0]));
                }
                Err(_) => {}
            }
        }
        merged
    }
}

/// What the commands on one event said, together.
#[derive(Default)]
struct Merged {
    denied: bool,
    reasons: Vec<String>,
    continues: Vec<String>,
    contexts: Vec<String>,
}

/// What a bundle's `SessionStart` commands added, in the session's state.
#[derive(Serialize, Deserialize)]
struct Started {
    /// The session they ran for: a fork's state has its parent's.
    session: SessionId,
    contexts: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Allow,
    Deny,
    Continue,
}

impl Decision {
    fn name(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Continue => "continue",
        }
    }
}

/// What one command said.
struct Said {
    decision: Option<Decision>,
    reason: Option<String>,
    context: Option<String>,
}

/// What a command printed, as an answer on `point`, or why it isn't one.
fn parse(point: HookPoint, out: &[u8]) -> Result<Said, String> {
    if out.iter().all(u8::is_ascii_whitespace) {
        return Ok(Said {
            decision: None,
            reason: None,
            context: None,
        });
    }
    let value: Value =
        serde_json::from_slice(out).map_err(|e| format!("its output isn't JSON: {e}"))?;
    let Value::Object(map) = value else {
        return Err("its output isn't a JSON object".into());
    };
    let text = |key: &str| -> Result<Option<String>, String> {
        match map.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("`{key}` isn't a string")),
        }
    };
    let decision = match text("decision")?.as_deref() {
        None => None,
        Some("allow") => Some(Decision::Allow),
        Some("deny") => Some(Decision::Deny),
        Some("continue") => Some(Decision::Continue),
        Some(other) => return Err(format!("unknown decision `{other}`")),
    };
    if let Some(d) = decision
        && !point.takes(d)
    {
        return Err(format!("{} doesn't take `{}`", point.name(), d.name()));
    }
    let reason = text("reason")?;
    if decision == Some(Decision::Continue) && reason.as_deref().is_none_or(str::is_empty) {
        return Err("`continue` without a `reason`".into());
    }
    Ok(Said {
        decision,
        reason,
        context: text("additional_context")?,
    })
}

/// Runs `command` with `input` on its standard input; gives what it printed, or why it failed.
async fn run_one(command: &CommandHook, env: &dyn Env, input: Vec<u8>) -> Result<Vec<u8>, String> {
    let mut spec = SpawnSpec::new(command.argv.clone());
    for (k, v) in &command.env {
        spec = spec.env(k, v);
    }
    let spawned: Spawned = env
        .spawn(spec)
        .await
        .map_err(|e| format!("it didn't start: {e}"))?;
    let Spawned {
        mut stdin,
        mut stdout,
        mut stderr,
        mut process,
        ..
    } = spawned;
    let limit = command.limits.output;
    let talk = async {
        // A command that doesn't read its input may close it first: that isn't a failure.
        let _ = stdin.write_all(&input).await;
        let _ = stdin.shutdown().await;
        drop(stdin);
        let (out, err) = try_join(
            read_capped(&mut stdout, limit),
            read_capped(&mut stderr, limit),
        )
        .await?;
        let code = process
            .wait()
            .await
            .map_err(|e| format!("waiting for it failed: {e}"))?;
        Ok::<_, String>((code, out, err))
    };
    let done = tokio::time::timeout(command.limits.timeout, talk).await;
    match done {
        Err(_) => {
            process.kill();
            Err(format!(
                "it ran past its {} ms timeout",
                command.limits.timeout.as_millis()
            ))
        }
        Ok(Err(e)) => {
            process.kill();
            Err(e)
        }
        Ok(Ok((0, out, _))) => Ok(out),
        Ok(Ok((code, _, err))) => {
            let err = String::from_utf8_lossy(&err);
            let err = err.trim();
            Err(if err.is_empty() {
                format!("it exited with {code}")
            } else {
                format!("it exited with {code}: {err}")
            })
        }
    }
}

/// Reads `r` to its end, failing past `limit` bytes.
async fn read_capped(r: &mut (impl AsyncRead + Unpin), limit: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut take = r.take(limit as u64 + 1);
    take.read_to_end(&mut buf)
        .await
        .map_err(|e| format!("reading its output failed: {e}"))?;
    if buf.len() > limit {
        return Err(format!("it wrote more than {limit} bytes"));
    }
    Ok(buf)
}
