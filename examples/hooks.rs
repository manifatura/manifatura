//! Behaviour as hooks: the loop decides nothing, the app composes what it wants.
//!
//! - an approval: `delete_note` asks on the terminal before it runs (`actions::ask`, a rule, and
//!   the `Actions` runner that asks);
//! - the words the model reads when a call fails, the agent's own;
//! - an input hook: `/notes` is answered locally, without a model call;
//! - a context meter after every step;
//! - an overflow handler that explains instead of compacting (compaction is never automatic).
//!
//! ```sh
//! MANIFATURA_MODEL=llamacpp/qwen3.5-9b cargo run --example hooks -- "Add a note 'buy milk', then delete it"
//! ```

use std::io::{BufRead, Write};

use manifatura::{
    Agent, ErrorKind, Event, Runtime, SessionId, Tool, ToolFailure, ToolResult, actions, hook,
    providers,
};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct Note {
    text: String,
}

/// Your UI: asks on the terminal whether the action may happen.
async fn ask_on_the_terminal(request: actions::Request) -> actions::Answer {
    let action = request.action;
    let question = format!("\nallow {} {}? [y/N] ", action.name, action.input);
    let yes = tokio::task::spawn_blocking(move || {
        eprint!("{question}");
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).ok();
        line.trim().eq_ignore_ascii_case("y")
    })
    .await
    .unwrap_or(false);
    match yes {
        true => actions::Answer::Allow,
        false => actions::Answer::Deny(Some("the user declined".into())),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let add = Tool::new("add_note", "Add a note.").run(|n: Note, cx| async move {
        let mut notes: Vec<String> = cx.state("notes").unwrap_or_default();
        notes.push(n.text);
        cx.set_state("notes", &notes);
        Ok(format!("{} notes", notes.len()))
    });
    let delete =
        Tool::new("delete_note", "Delete a note by its text.").run(|n: Note, cx| async move {
            let mut notes: Vec<String> = cx.state("notes").unwrap_or_default();
            notes.retain(|t| *t != n.text);
            cx.set_state("notes", &notes);
            Ok(format!("{} notes", notes.len()))
        });

    let agent = Agent::new("You keep the user's notes with your tools.")
        .tools([&add, &delete])
        .hooks(actions::ask(["delete_note"]))
        // The loop reports why a call has no result; the agent says it to the model.
        .on(|mut e: hook::ToolResult, _cx| async move {
            if let Err(failure) = &e.result {
                let text = match failure {
                    ToolFailure::Denied { reason } => reason.clone(),
                    ToolFailure::Unknown { known } => {
                        format!("No such tool. The tools are: {}", known.join(", "))
                    }
                    other => other.to_string(),
                };
                e.result = Ok(ToolResult::error(text));
            }
            e
        })
        .on(|e: hook::Input, cx| async move {
            if e.text.trim() != "/notes" {
                return Some(e);
            }
            let notes: Vec<String> = cx.state("notes").unwrap_or_default();
            println!("notes: {notes:?}");
            None
        })
        .on(|e: hook::StepEnd, _cx| async move {
            if let Some(window) = e.context_window {
                eprintln!("[context {}/{window} tokens]", e.context_tokens);
            }
        })
        .on(|e: hook::ModelError, _cx| async move {
            if e.error.kind == ErrorKind::ContextOverflow {
                eprintln!("[context full: compact the session (Session::compact) and try again]");
            }
            hook::Recover::Fail
        });

    let rt = Runtime::builder()
        .provider(providers::from_env()?)
        // Asks the `Authorize` hooks, such as the one `ask` added, before each call runs.
        .runner(actions::Actions::new().on_approval(ask_on_the_terminal))
        .build();
    let session = rt.session(&agent, SessionId::new());
    let prompt = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let prompt = if prompt.is_empty() {
        "Add a note 'buy milk', then delete it.".into()
    } else {
        prompt
    };

    for input in [prompt, "/notes".to_string()] {
        let mut turn = session.prompt(input).await?;
        while let Some(event) = turn.next_event().await {
            match event {
                Event::TextDelta { text, .. } => {
                    print!("{text}");
                    std::io::stdout().flush()?;
                }
                Event::ActionResult { name, sent, .. } => eprintln!("\n{name} → {}", sent.output),
                _ => {}
            }
        }
        turn.wait().await?;
        println!();
    }
    Ok(())
}
