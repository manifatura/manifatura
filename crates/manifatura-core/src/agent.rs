//! Agent definitions: instructions, tools, model settings and hooks.

use std::future::Future;
use std::sync::Arc;

use crate::env::Env;
use crate::hook::HookEvent;
use crate::hooks::{HookCx, Hooks};
use crate::runner::{Runner, ToolRunner};
use crate::tool::Tool;
use crate::types::{Effort, Message, ToolSpec};

/// Counts tokens the provider hasn't: the messages after its last report, and a system prompt
/// with its tools before the first. Set with [`Agent::estimator`].
pub trait Estimator: Send + Sync {
    /// The tokens of one message.
    fn message(&self, message: &Message) -> u64;
    /// The tokens of a system prompt and the tools sent with it.
    fn prompt(&self, system: &str, tools: &[ToolSpec]) -> u64;
}

/// What an agent is: its instructions and tools, model settings, and the hooks that make up
/// its behaviour. Everything that changes per step (dynamic tools, prompt changes) is a
/// [`Step`](crate::hook::Step) hook.
#[derive(Clone)]
pub struct Agent {
    pub(crate) name: String,
    pub(crate) instructions: String,
    pub(crate) tools: Vec<Tool>,
    pub(crate) model: Option<String>,
    pub(crate) max_tokens: Option<u32>,
    pub(crate) reasoning: Option<Effort>,
    pub(crate) abort_grace: Option<std::time::Duration>,
    pub(crate) estimator: Option<Arc<dyn Estimator>>,
    pub(crate) hooks: Hooks,
    pub(crate) env: Option<Arc<dyn Env>>,
    pub(crate) runner: Option<Runner>,
    pub(crate) context_window: Option<u32>,
}

impl Agent {
    /// An agent with these instructions (its system prompt), no tools and no hooks.
    pub fn new(instructions: impl Into<String>) -> Self {
        Self {
            name: "agent".into(),
            instructions: instructions.into(),
            tools: Vec::new(),
            model: None,
            max_tokens: None,
            reasoning: None,
            abort_grace: None,
            estimator: None,
            hooks: Hooks::new(),
            env: None,
            runner: None,
            context_window: None,
        }
    }

    /// The name recorded in the session header. Defaults to `agent`.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// A model specifier such as `llamacpp/gemma` or `openai/gpt-5.5`.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Offers `tool` to the model.
    pub fn tool(mut self, tool: impl AsRef<Tool>) -> Self {
        self.tools.push(tool.as_ref().clone());
        self
    }

    /// Offers each of `tools` to the model.
    pub fn tools<T: AsRef<Tool>>(mut self, tools: impl IntoIterator<Item = T>) -> Self {
        self.tools
            .extend(tools.into_iter().map(|t| t.as_ref().clone()));
        self
    }

    /// Adds a hook for the event type `E` (see [`hook`](crate::hook)).
    pub fn on<E, F, Fut>(mut self, f: F) -> Self
    where
        E: HookEvent,
        F: Fn(E, HookCx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = E::Out> + Send + 'static,
    {
        self.hooks.add(f);
        self
    }

    /// Adds a bundle of hooks, after the ones already added.
    pub fn hooks(mut self, hooks: Hooks) -> Self {
        self.hooks.extend(hooks);
        self
    }

    /// The environment for this agent's tools, instead of the one its session would have: its
    /// parent session's, for a session started by another, else the runtime's.
    pub fn env(mut self, env: impl Env + 'static) -> Self {
        self.env = Some(Arc::new(env));
        self
    }

    /// How this agent's tool calls run ([`ToolRunner`]), instead of the runner its session would
    /// have: its parent session's, for a session started by another, else the runtime's.
    pub fn runner(mut self, runner: impl ToolRunner) -> Self {
        self.runner = Some(Runner::new(runner));
        self
    }

    /// The model's context window, overriding what the provider reports. Only reported (in
    /// events and status); nothing acts on it unless a hook does.
    pub fn context_window(mut self, tokens: u32) -> Self {
        self.context_window = Some(tokens);
        self
    }

    /// The most output tokens per model call. Unset, the provider decides.
    pub fn max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = Some(n);
        self
    }

    /// How much the model reasons. Unset, the provider's default; a session's own choice wins.
    pub fn reasoning(mut self, effort: Effort) -> Self {
        self.reasoning = Some(effort);
        self
    }

    /// How long an aborted turn waits for its running tool calls to stop. A call still running
    /// then is recorded as interrupted and its future dropped; whatever it started outside that
    /// future, such as a process, may still be running. Unset, the turn waits for every call
    /// to return.
    pub fn abort_grace(mut self, wait: std::time::Duration) -> Self {
        self.abort_grace = Some(wait);
        self
    }

    /// Counts the tokens no provider has reported yet: the messages since its last report,
    /// and a prompt before the first. Context use (`context_tokens` in events, hooks and
    /// [`SessionStatus`](crate::SessionStatus)) and where compaction cuts follow it. Unset,
    /// nothing is estimated: context use is what the provider last reported.
    /// `kit::tokens::Chars` is a ready-made one.
    pub fn estimator(mut self, estimator: impl Estimator + 'static) -> Self {
        self.estimator = Some(Arc::new(estimator));
        self
    }

    /// The name given with [`name`](Self::name).
    pub fn agent_name(&self) -> &str {
        &self.name
    }

    /// The system prompt the agent was built with. `Step` hooks may change it per call.
    pub fn instructions(&self) -> &str {
        &self.instructions
    }

    /// The tools the agent was built with. `Step` hooks may change them per call.
    pub fn tool_list(&self) -> &[Tool] {
        &self.tools
    }

    /// The same agent with other instructions, e.g. rebuilt after the app's catalog changed.
    /// Sessions already open keep the agent they were opened with.
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    /// The same agent with `tool` in place of the one of the same name, or added.
    pub fn with_tool(mut self, tool: impl AsRef<Tool>) -> Self {
        let tool = tool.as_ref().clone();
        match self.tools.iter_mut().find(|t| t.name() == tool.name()) {
            Some(have) => *have = tool,
            None => self.tools.push(tool),
        }
        self
    }

    /// The same agent without the tool called `name`.
    pub fn without_tool(mut self, name: &str) -> Self {
        self.tools.retain(|t| t.name() != name);
        self
    }
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("name", &self.name)
            .field("model", &self.model)
            .field("tools", &self.tools)
            .finish_non_exhaustive()
    }
}
