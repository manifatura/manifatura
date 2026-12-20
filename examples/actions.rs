//! The whole composition of actions: a runner that asks before each call and keeps a journal
//! of it in files, waits answered from any process, and rules that ask a person on the
//! terminal. Run it twice to see a deploy waiting across processes.
//!
//! ```sh
//! MANIFATURA_MODEL=llamacpp/qwen3.5-9b cargo run --example actions -- "Note 'ship', then deploy"
//! cargo run --example actions -- --approve   # answers the deploy and resumes the session
//! ```

use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

use manifatura::actions::{Actions, Answer, ApprovalEvent, Approvals};
use manifatura::durable::{Durable, DurableApprovals, FileStorage, Resume, Storage};
use manifatura::policy::{Effect, Policy};
use manifatura::tools::fetch::{FetchLimits, OtherHost, PrivateHosts, WebFetch};
use manifatura::{Agent, Event, Runtime, SessionId, Tool, TurnOutcome, providers};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct Note {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct Deploy {
    target: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn Storage> = Arc::new(FileStorage::open(".manifatura-actions-example")?);
    // After a crash, a note is written again; a deploy waits for someone to say.
    let durable = Durable::new(storage.clone(), None, |r| async move {
        match r.call.name.as_str() {
            "note" => Resume::RunAgain,
            _ => Resume::Suspend {
                kind: "interrupted".into(),
                data: serde_json::json!({ "tool": r.call.name, "input": r.call.input }),
            },
        }
    });
    let waits = DurableApprovals::new(storage);
    let approvals = Approvals::new();
    // Notes are fine; anything else asks on the terminal.
    let policy = Policy::new()
        .default_for("note", Effect::Allow)
        .default(Effect::Ask);

    let rt = Runtime::builder()
        .provider(providers::from_env()?)
        .runner(Actions::new(durable.clone()))
        .hooks(durable.hooks())
        .hooks(durable.gates([waits.gate_by(|a| a.name == "deploy", "deploy approval")]))
        .hooks(policy.hooks(&approvals))
        .build();

    let note = Tool::new("note", "Write a note.")
        .run(|n: Note, _cx| async move { Ok(format!("noted: {}", n.text)) });
    let deploy = Tool::new("deploy", "Deploy to a target.")
        .run(|d: Deploy, _cx| async move { Ok(format!("deployed to {}", d.target)) });
    // A redirect to another host is a fetch of where it goes, decided by the policy.
    let fetch = WebFetch {
        other_host: OtherHost::Authorize,
        private_hosts: PrivateHosts::Refuse,
        user_agent: "actions-example/1.0".into(),
        limits: FetchLimits {
            redirects: 10,
            url_chars: 2000,
            page_bytes: 10 * 1024 * 1024,
            chars: 50_000,
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(30),
            deadline: Duration::from_secs(120),
        },
    }
    .tool();
    let agent = Agent::new("You take notes, read the web and deploy.").tools([note, deploy, fetch]);
    let session = rt.session(&agent, SessionId::from("actions-example"));

    // Questions the policy asks, answered on the terminal.
    let answering = approvals.clone();
    tokio::spawn(async move {
        let mut events = answering.subscribe();
        while let Ok(ApprovalEvent::Requested(r)) = events.recv().await {
            let question = format!("\nallow {} {}? [y/N] ", r.action.name, r.action.input);
            let yes = tokio::task::spawn_blocking(move || {
                eprint!("{question}");
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line).ok();
                line.trim().eq_ignore_ascii_case("y")
            })
            .await
            .unwrap_or(false);
            let answer = match yes {
                true => Answer::Allow,
                false => Answer::Deny(Some("the user declined".into())),
            };
            answering.answer(&r.id, answer);
        }
    });

    let args: Vec<String> = std::env::args().skip(1).collect();
    let turn = if args.first().map(String::as_str) == Some("--approve") {
        for wait in waits.pending(None).await? {
            eprintln!("approving {} {}", wait.tool, wait.data);
            waits.allow(&wait.token).await?;
        }
        session.resume().await?
    } else {
        let prompt = match args.join(" ") {
            p if p.is_empty() => "Note 'ship it', then deploy to staging.".to_string(),
            p => p,
        };
        session.prompt(prompt).await?
    };

    let mut turn = turn;
    while let Some(event) = turn.next_event().await {
        if let Event::TextDelta { text, .. } = event {
            print!("{text}");
            std::io::stdout().flush()?;
        }
    }
    if let TurnOutcome::Suspended(s) = turn.wait().await? {
        println!("\nwaiting for {}: run again with --approve", s.kind);
    }
    println!();
    Ok(())
}
