//! Actions composed: rules that say what needs a person, a runner that keeps each call in files,
//! and answers given from any process. Run it twice to see a deploy waiting across processes.
//!
//! ```sh
//! MANIFATURA_MODEL=llamacpp/qwen3.5-9b cargo run --example actions -- "Note 'ship', then deploy"
//! cargo run --example actions -- --approve   # answers the deploy and resumes the session
//! ```

use std::io::Write;
use std::time::Duration;

use manifatura::actions::Actions;
use manifatura::durable::{Durable, DurableActions, FileStorage, Recovery};
use manifatura::policy::{Effect, Policy};
use manifatura::store::JsonlStore;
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
    // Notes are fine; anything else waits for a person.
    let policy = Policy::new().allow(["note"]).default(Effect::Ask);
    // After a crash, a note is written again; anything else cut short waits too.
    let durable = Durable::from(FileStorage::open(".manifatura-actions-example/durable")?)
        .recovery(Recovery::new().retry(["note"]));
    let approvals = durable.approvals();

    let rt = Runtime::builder()
        .provider(providers::from_env()?)
        // The conversation; `durable` keeps the calls in flight and the answers.
        .store(JsonlStore::new(".manifatura-actions-example/sessions")?)
        .runner(Actions::new().authorize(policy).durable(durable))
        .build();

    let note = Tool::new("note", "Write a note.")
        .run(|n: Note, _cx| async move { Ok(format!("noted: {}", n.text)) });
    let deploy = Tool::new("deploy", "Deploy to a target.")
        .run(|d: Deploy, _cx| async move { Ok(format!("deployed to {}", d.target)) });
    // A redirect to another host is a fetch of where it goes: the policy asks about it, and it
    // is refused, since a running tool can't wait for a later answer.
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

    let args: Vec<String> = std::env::args().skip(1).collect();
    let turn = if args.first().map(String::as_str) == Some("--approve") {
        for wait in approvals.pending(None).await? {
            eprintln!("approving {} {}", wait.tool, wait.data);
            approvals.allow(&wait.token).await?;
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
