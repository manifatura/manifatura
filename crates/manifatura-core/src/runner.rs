//! How a resolved tool call runs: the [`ToolRunner`] strategy.

use std::any::Any;
use std::sync::Arc;

use async_trait::async_trait;

use crate::hooks::Hooks;
use crate::tool::{Tool, ToolCx, ToolOutcome};
use crate::types::ToolCall;

/// Runs a tool call the loop has resolved: its `ToolCall` hooks have changed it as they will,
/// its tool is known and its input is a JSON object. Without a runner, the loop invokes the
/// tool (`tool.call(call.input, cx)`).
///
/// A runner decides what happens around the run, such as asking first or keeping a record, and
/// answers with the call's outcome. Set it with
/// [`RuntimeBuilder::runner`](crate::RuntimeBuilder::runner), or for one agent with
/// [`Agent::runner`](crate::Agent::runner); a session started by another runs with its
/// parent's unless its agent sets one.
///
/// The contract, which `manifatura-testing`'s `RunnerChecks` runs against an implementation:
///
/// - it answers with the call's outcome: the tool's own, or one in its place (such as
///   [`ToolFailure::Denied`](crate::ToolFailure::Denied) or
///   [`ToolFailure::Suspended`](crate::ToolFailure::Suspended));
/// - it invokes the tool at most once per call;
/// - it stops waiting when the turn is aborted ([`ToolCx::abort`]);
/// - it leaves the session to the loop: it writes through `cx` (state, custom records) and
///   never appends to the session itself.
#[async_trait]
pub trait ToolRunner: Send + Sync + 'static {
    /// Runs `call` with `tool`, in the call's context.
    async fn run(&self, call: &ToolCall, tool: &Tool, cx: ToolCx) -> ToolOutcome;

    /// The hooks it needs in each session that runs its calls through it, before the
    /// runtime's and the agent's own. Read once, when it is set.
    fn hooks(&self) -> Hooks {
        Hooks::new()
    }

    /// The runner inside, for one that wraps another, such as to trace it. Hooks that look for
    /// the one inside by its type ([`HookCx::runner`](crate::HookCx::runner)) then find it.
    /// A wrapper passes [`hooks`](Self::hooks) on too.
    ///
    /// ```
    /// # use async_trait::async_trait;
    /// # use manifatura_core::{AnyRunner, Hooks, Tool, ToolCall, ToolCx, ToolOutcome, ToolRunner};
    /// struct Timed<R>(R);
    ///
    /// #[async_trait]
    /// impl<R: ToolRunner> ToolRunner for Timed<R> {
    ///     async fn run(&self, call: &ToolCall, tool: &Tool, cx: ToolCx) -> ToolOutcome {
    ///         let began = std::time::Instant::now();
    ///         let outcome = self.0.run(call, tool, cx).await;
    ///         eprintln!("{} took {:?}", call.name, began.elapsed());
    ///         outcome
    ///     }
    ///     fn hooks(&self) -> Hooks {
    ///         self.0.hooks()
    ///     }
    ///     fn inner(&self) -> Option<&dyn AnyRunner> {
    ///         Some(&self.0)
    ///     }
    /// }
    /// ```
    fn inner(&self) -> Option<&dyn AnyRunner> {
        None
    }
}

/// Any [`ToolRunner`], findable by its type: what [`ToolRunner::inner`] gives. Every runner is
/// one.
pub trait AnyRunner: ToolRunner + Any {}

impl<R: ToolRunner> AnyRunner for R {}

/// A runner as a session holds it: callable, and findable by its type.
#[derive(Clone)]
pub(crate) struct Runner {
    pub(crate) run: Arc<dyn AnyRunner>,
    pub(crate) hooks: Hooks,
}

impl Runner {
    pub(crate) fn new<R: ToolRunner>(runner: R) -> Self {
        let r = Arc::new(runner);
        Self {
            hooks: r.hooks(),
            run: r,
        }
    }

    /// The runner, or the first one inside it, that is an `R`.
    pub(crate) fn get<R: ToolRunner>(&self) -> Option<&R> {
        let mut runner: &dyn AnyRunner = self.run.as_ref();
        loop {
            let any: &dyn Any = runner;
            if let Some(found) = any.downcast_ref::<R>() {
                return Some(found);
            }
            runner = runner.inner()?;
        }
    }
}

/// Runs `call` through `runner`, or invokes the tool without one.
pub(crate) async fn run(
    runner: Option<&Runner>,
    call: &ToolCall,
    tool: &Tool,
    cx: ToolCx,
) -> ToolOutcome {
    match runner {
        Some(r) => r.run.run(call, tool, cx).await,
        None => tool.call(call.input.clone(), cx).await,
    }
}
