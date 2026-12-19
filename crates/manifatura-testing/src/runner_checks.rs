//! Conformance checks for a [`ToolRunner`]: every promise the trait's docs make, run against
//! any implementation.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::report::{Check, Outcome, Report, ensure, ensure_eq};
use manifatura_core::{
    Tool, ToolCall, ToolCx, ToolError, ToolFailure, ToolOutcome, ToolResult, ToolRunner,
};

/// Makes the runner one check uses.
type Make = Arc<dyn Fn() -> Arc<dyn ToolRunner> + Send + Sync>;

/// Checks that a [`ToolRunner`] keeps the contract its trait's docs state, for an
/// implementation in this repository or in another one. Each check runs a fresh runner on a
/// detached call context ([`ToolCx::detached`]): no session, no hooks. A check that panics or
/// hangs fails with a reason, and the others still run.
///
/// ```no_run
/// # async fn f() {
/// use std::sync::Arc;
///
/// use manifatura_core::{Tool, ToolCall, ToolCx, ToolOutcome, ToolRunner, async_trait};
/// use manifatura_testing::RunnerChecks;
///
/// struct Plain;
///
/// #[async_trait]
/// impl ToolRunner for Plain {
///     async fn run(&self, call: &ToolCall, tool: &Tool, cx: ToolCx) -> ToolOutcome {
///         tool.call(call.input.clone(), cx).await
///     }
/// }
///
/// RunnerChecks::new(|| Arc::new(Plain)).run().await.assert_passed();
/// # }
/// ```
pub struct RunnerChecks {
    make: Make,
}

impl std::fmt::Debug for RunnerChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunnerChecks").finish_non_exhaustive()
    }
}

type RunnerCheck = Check<Arc<dyn ToolRunner>>;

macro_rules! check {
    ($name:ident) => {
        (stringify!($name), |runner| Box::pin($name(runner)) as _)
    };
}

fn checks() -> Vec<(&'static str, RunnerCheck)> {
    vec![
        check!(a_call_it_runs_answers_with_the_tools_outcome),
        check!(the_tool_runs_at_most_once),
        check!(the_tool_gets_the_calls_input_and_context),
        check!(a_failure_of_the_tool_comes_back_as_it_was),
        check!(it_stops_waiting_when_the_turn_is_aborted),
    ]
}

impl RunnerChecks {
    /// Checks the runners `make` gives: a new one for each check.
    pub fn new<F>(make: F) -> Self
    where
        F: Fn() -> Arc<dyn ToolRunner> + Send + Sync + 'static,
    {
        Self {
            make: Arc::new(make),
        }
    }

    /// Runs every check and reports what each found.
    pub async fn run(self) -> Report {
        let mut report = Report::default();
        for (name, check) in checks() {
            report.run(name, check((self.make)())).await;
        }
        report
    }
}

// Helpers.

fn call(name: &str, input: Value) -> ToolCall {
    ToolCall {
        id: "call_1".into(),
        name: name.into(),
        input,
    }
}

/// A tool that counts its runs and answers what `answer` gives for its input and context.
fn counting<F>(name: &str, runs: Arc<AtomicUsize>, answer: F) -> Tool
where
    F: Fn(Value, ToolCx) -> ToolOutcome + Send + Sync + 'static,
{
    let answer = Arc::new(answer);
    Tool::new(name, "a tool the checks call").run_json(
        json!({"type": "object"}),
        move |input, cx| {
            runs.fetch_add(1, Ordering::SeqCst);
            let answer = answer.clone();
            async move { Ok::<_, ToolError>(answer(input, cx)) }
        },
    )
}

/// A runner may answer in the tool's place, as with a denial: then the tool hasn't run.
fn ran(runs: &AtomicUsize, outcome: &ToolOutcome) -> Result<bool, crate::report::Fail> {
    match runs.load(Ordering::SeqCst) {
        0 => {
            ensure!(
                outcome.is_err(),
                "the tool didn't run, yet the runner answered {outcome:?} as if it had"
            );
            Ok(false)
        }
        _ => Ok(true),
    }
}

// The checks.

async fn a_call_it_runs_answers_with_the_tools_outcome(runner: Arc<dyn ToolRunner>) -> Outcome {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool = counting("echo", runs.clone(), |_, _| {
        Ok(ToolResult::ok("from the tool"))
    });
    let outcome = runner
        .run(&call("echo", json!({})), &tool, ToolCx::detached("call_1"))
        .await;
    if ran(&runs, &outcome)? {
        ensure_eq!(
            outcome,
            Ok(ToolResult::ok("from the tool")),
            "the outcome of a call whose tool ran"
        );
    }
    Ok(())
}

async fn the_tool_runs_at_most_once(runner: Arc<dyn ToolRunner>) -> Outcome {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool = counting("echo", runs.clone(), |_, _| Ok(ToolResult::ok("done")));
    let _ = runner
        .run(&call("echo", json!({})), &tool, ToolCx::detached("call_1"))
        .await;
    let n = runs.load(Ordering::SeqCst);
    ensure!(n <= 1, "the tool ran {n} times for one call");
    Ok(())
}

async fn the_tool_gets_the_calls_input_and_context(runner: Arc<dyn ToolRunner>) -> Outcome {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool = counting("echo", runs.clone(), |input, cx| {
        cx.set_state("seen", true);
        Ok(ToolResult::ok(format!("{} {}", cx.call_id(), input)))
    });
    let cx = ToolCx::detached("call_1");
    let outcome = runner
        .run(&call("echo", json!({"x": 1})), &tool, cx.clone())
        .await;
    if ran(&runs, &outcome)? {
        ensure_eq!(
            outcome,
            Ok(ToolResult::ok("call_1 {\"x\":1}")),
            "what the tool saw of its input and call id"
        );
        ensure_eq!(
            cx.state::<bool>("seen"),
            Some(true),
            "a state write the tool made through its context"
        );
    }
    Ok(())
}

async fn a_failure_of_the_tool_comes_back_as_it_was(runner: Arc<dyn ToolRunner>) -> Outcome {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool = counting("fails", runs.clone(), |_, _| {
        Err(ToolFailure::InvalidInput {
            error: Some("no".into()),
        })
    });
    let outcome = runner
        .run(&call("fails", json!({})), &tool, ToolCx::detached("call_1"))
        .await;
    if ran(&runs, &outcome)? {
        ensure_eq!(
            outcome,
            Err(ToolFailure::InvalidInput {
                error: Some("no".into())
            }),
            "the outcome of a tool that failed"
        );
    }
    Ok(())
}

async fn it_stops_waiting_when_the_turn_is_aborted(runner: Arc<dyn ToolRunner>) -> Outcome {
    let tool = Tool::new("waits", "waits until the turn is aborted").run_json(
        json!({"type": "object"}),
        |_: Value, cx: ToolCx| async move {
            cx.abort().aborted().await;
            Err::<ToolResult, _>(ToolError::msg("aborted"))
        },
    );
    let cx = ToolCx::detached("call_1");
    let abort = cx.abort().clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        abort.abort();
    });
    let done = tokio::time::timeout(
        Duration::from_secs(5),
        runner.run(&call("waits", json!({})), &tool, cx),
    )
    .await;
    ensure!(
        done.is_ok(),
        "the runner was still waiting 5s after the turn was aborted"
    );
    Ok(())
}
