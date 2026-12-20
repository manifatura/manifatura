//! Headless / scriptable execution for rho (`rho -p`, `--json`, `--attach`, `--auto`, plus
//! `rho waits`, `rho approve`, and `rho deny`), backed by `manifatura-durable`.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use manifatura::actions::{Answer, ApprovalEvent};
use manifatura::durable::{DurableApprovals, Gate, GateDecision, Storage};
use manifatura::policy::{Context as PolicyContext, Effect, Policy};
use manifatura::store::JsonlStore;
use manifatura::{Event, TurnOutcome};
use serde_json::json;

use crate::agent::{self, ChatOptions};
use crate::mcp::{self, Status};
use crate::provider::Connections;

/// Exit code returned when a headless turn suspends waiting for a durable approval.
pub(crate) const EXIT_SUSPENDED: i32 = 2;

/// Options for a single headless run (`rho -p`).
pub(crate) struct HeadlessOptions {
    /// Prompt text (`"-"` reads stdin; `""` resumes an existing session without adding a prompt).
    pub(crate) prompt: String,
    /// Emit newline-delimited JSON events and final outcome object instead of plain text.
    pub(crate) json: bool,
    /// Explicit `--attach` paths or URLs.
    pub(crate) attach: Vec<String>,
    /// Enable auto mode (allows non-guarded defaults without suspending; guards still suspend).
    pub(crate) auto: bool,
}

/// Builds a `manifatura-durable` [`Gate`] from `policy` for headless mode: `Allow` passes,
/// `Deny` denies, and `Ask` suspends, the wait kept in `Storage`, so the process can exit and
/// resume later after `rho approve <token>`.
pub(crate) fn policy_gate(policy: Policy) -> Gate {
    Gate::new(move |action, cx| {
        let p_cx = PolicyContext::new(cx.session_id()).agent(cx.agent_name());
        let verdict = policy.decide(action, p_cx);
        match verdict.effect {
            Effect::Allow => GateDecision::Allow,
            Effect::Deny => {
                let reason = verdict
                    .rule
                    .map(|r| format!("denied by rule {r}"))
                    .unwrap_or_else(|| "denied by policy".into());
                GateDecision::Deny(reason)
            }
            Effect::Ask => GateDecision::Suspend {
                kind: "approval".into(),
                data: json!({
                    "tool": action.name,
                    "input": action.input,
                    "guard": verdict.guard,
                }),
            },
        }
    })
}

/// Runs one headless turn and returns a process exit code (`0` on reply, `2` on suspension).
pub(crate) async fn run(
    cwd: PathBuf,
    store: Arc<JsonlStore>,
    journal: Arc<dyn Storage>,
    mut chat: ChatOptions,
    mcp: Vec<(String, mcp::Entry)>,
    opts: HeadlessOptions,
) -> Result<i32> {
    let prompt = if opts.prompt == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("reading prompt from stdin")?;
        buf
    } else {
        opts.prompt
    };

    let mut attachments = Vec::new();
    for spec in &opts.attach {
        attachments.push(agent::media::resolve_attachment(spec, &cwd)?);
    }
    let (mentioned, mention_problems) = agent::media::extract_mentions(&prompt, &cwd);
    for problem in mention_problems {
        eprintln!("warning: {problem}");
    }
    attachments.extend(mentioned);

    chat.headless = true;
    let mut prepared =
        agent::prepare(cwd, store, journal, chat, mcp.clone(), Connections::load()).await?;
    prepared.auto.set(opts.auto);

    if prepared.connections.is_empty() {
        bail!("no provider connected; run `rho auth login` or set a provider API key");
    }
    // Listing the models is also how a provider learns each one's window and reasoning levels, which compaction
    // and efforts go by, so it happens even when `--model` names one.
    let (models, problems) = prepared.connections.models(&prepared.registry).await;
    for problem in problems {
        eprintln!("warning: could not list models: {problem}");
    }
    if prepared.model.is_empty() {
        let Some(first) = models.first() else {
            bail!("no model configured and no connected provider lists models; pass `--model`");
        };
        prepared.model = first.slug.clone();
        prepared.agent = prepared.agent.model(prepared.model.clone());
    }

    // Both new and resumed turns need the server tools before the session opens.
    for server in mcp::start(mcp).await {
        match &server.status {
            Status::NeedsSignIn => {
                eprintln!(
                    "warning: MCP server {:?} needs sign-in; run `rho mcp login {}`",
                    server.name, server.name
                );
            }
            Status::Failed(problem) => {
                eprintln!("warning: MCP server {:?}: {problem}", server.name);
            }
            _ => {}
        }
        prepared.set_mcp_status(&server.name, server.status);
    }

    // Deny any non-tool interactive `hook::Authorize` requests (e.g. cross-host redirects) so
    // headless mode never blocks waiting on a TTY modal.
    let approvals = prepared.approvals.clone();
    let (pending_asks, mut ask_rx) = approvals.watch();
    for req in pending_asks {
        approvals.answer(
            &req.id,
            Answer::Deny(Some(
                "headless mode: interactive authorization unavailable".into(),
            )),
        );
    }
    let watcher = tokio::spawn(async move {
        while let Ok(ev) = ask_rx.recv().await {
            if let ApprovalEvent::Requested(req) = ev {
                approvals.answer(
                    &req.id,
                    Answer::Deny(Some(
                        "headless mode: interactive authorization unavailable".into(),
                    )),
                );
            }
        }
    });

    let session = prepared.session();
    let session_id = prepared.id.clone();
    if !prepared.model.is_empty() {
        let _ = session.set_model(prepared.model.clone()).await;
    }
    if prepared.effort.is_some() {
        let _ = session.set_reasoning(prepared.effort.into()).await;
    }
    if !attachments.is_empty() {
        prepared.media.queue(&session_id, attachments);
    }

    let mut turn = if prompt.trim().is_empty() {
        session.resume().await?
    } else {
        session.prompt(prompt).await?
    };

    let mut streamed_any = false;
    let mut ended_with_newline = false;
    while let Some(ev) = turn.next_event().await {
        if opts.json {
            println!("{}", serde_json::to_string(&ev)?);
        } else if let Event::TextDelta { text, .. } = ev {
            streamed_any = true;
            ended_with_newline = text.ends_with('\n');
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
    }
    let outcome = turn.wait().await;
    watcher.abort();

    match outcome? {
        TurnOutcome::Replied(reply) => {
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "type": "outcome",
                        "status": "completed",
                        "session": session_id.as_str(),
                        "turn": reply.turn,
                        "text": reply.text,
                        "usage": reply.usage,
                    }))?
                );
            } else if !streamed_any {
                if !reply.text.is_empty() {
                    println!("{}", reply.text);
                }
            } else if !ended_with_newline {
                println!();
            }
            Ok(0)
        }
        TurnOutcome::Suspended(s) => {
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "type": "outcome",
                        "status": "suspended",
                        "session": session_id.as_str(),
                        "turn": s.turn,
                        "kind": s.kind,
                        "data": s.data,
                        "usage": s.usage,
                    }))?
                );
            } else {
                if streamed_any && !ended_with_newline {
                    println!();
                }
                let token = s.data["token"].as_str().unwrap_or("<unknown>");
                let tool = s.data["tool"].as_str().unwrap_or("tool");
                eprintln!("Suspended ({}) waiting on `{tool}`.", s.kind);
                eprintln!("  Approve: rho approve {token}");
                eprintln!("  Deny:    rho deny {token}");
                eprintln!("  Resume:  rho --resume {} -p \"\"", session_id.as_str());
            }
            Ok(EXIT_SUSPENDED)
        }
        _ => Ok(0),
    }
}

/// Prints all pending durable waits in `journal`.
pub(crate) async fn waits(journal: &Arc<dyn Storage>, json_out: bool) -> Result<()> {
    let approvals = DurableApprovals::new(journal.clone());
    let pending = approvals.pending(None).await?;
    if json_out {
        println!("{}", serde_json::to_string(&pending)?);
        return Ok(());
    }
    if pending.is_empty() {
        println!("No pending approvals in this directory.");
        return Ok(());
    }
    for w in pending {
        println!(
            "{}  {}  {}  ({})",
            w.token,
            w.session.as_str(),
            w.tool,
            w.kind
        );
    }
    Ok(())
}

/// Approves a suspended durable wait `token` in `journal`.
pub(crate) async fn approve(journal: &Arc<dyn Storage>, token: &str) -> Result<()> {
    let approvals = DurableApprovals::new(journal.clone());
    let wait = approvals.allow(token).await?;
    println!(
        "Approved `{}` for session {}. Resume with:\n  rho --resume {} -p \"\"",
        wait.tool,
        wait.session.as_str(),
        wait.session.as_str()
    );
    Ok(())
}

/// Denies a suspended durable wait `token` in `journal`.
pub(crate) async fn deny(journal: &Arc<dyn Storage>, token: &str, reason: &str) -> Result<()> {
    let approvals = DurableApprovals::new(journal.clone());
    let wait = approvals.deny(token, reason).await?;
    println!(
        "Denied `{}` for session {}. Resume with:\n  rho --resume {} -p \"\"",
        wait.tool,
        wait.session.as_str(),
        wait.session.as_str()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use manifatura::actions::Actions;
    use manifatura::durable::{Durable, MemoryStorage};
    use manifatura::{Agent, MemoryStore, Runtime, SessionId, Tool, testing::ScriptedProvider};

    #[tokio::test]
    async fn headless_policy_gate_suspends_ask_calls_and_approves_across_resume() {
        let policy = Policy::new()
            .default(Effect::Ask)
            .default_for("read", Effect::Allow);
        let journal: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let durable = Durable::new(journal.clone(), None, crate::agent::on_resume);

        let read_runs = Arc::new(AtomicUsize::new(0));
        let exec_runs = Arc::new(AtomicUsize::new(0));
        let r_runs = read_runs.clone();
        let e_runs = exec_runs.clone();
        let read = Tool::new("read", "reads").run_json(json!({"type": "object"}), move |_, _| {
            r_runs.fetch_add(1, Ordering::SeqCst);
            async { Ok("ok") }
        });
        let exec =
            Tool::new("exec_command", "runs").run_json(json!({"type": "object"}), move |_, _| {
                e_runs.fetch_add(1, Ordering::SeqCst);
                async { Ok("ran") }
            });

        let p = ScriptedProvider::new()
            .calls(&[("read", json!({})), ("exec_command", json!({"cmd": "ls"}))])
            .text("finished");
        let rt = Runtime::builder()
            .provider(p)
            .store(Arc::new(MemoryStore::new()))
            .model("m")
            .runner(Actions::new(durable.clone()))
            .build();
        let agent = Agent::new("x")
            .tool(read)
            .tool(exec)
            .hooks(durable.hooks())
            .hooks(durable.gates([policy_gate(policy)]));
        let session = rt.session(&agent, SessionId::from("h-1"));

        let susp = session
            .prompt("run ls")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_suspended()
            .expect("suspended on exec_command");
        assert_eq!(susp.kind, "approval");
        assert_eq!(read_runs.load(Ordering::SeqCst), 1);
        assert_eq!(exec_runs.load(Ordering::SeqCst), 0);

        let token = susp.data["token"].as_str().unwrap();
        approve(&journal, token).await.unwrap();

        let reply = session
            .resume()
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_reply()
            .expect("replied after approval");
        assert_eq!(reply.text, "finished");
        assert_eq!(read_runs.load(Ordering::SeqCst), 1);
        assert_eq!(exec_runs.load(Ordering::SeqCst), 1);
    }
}
