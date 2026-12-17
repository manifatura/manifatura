//! An agent that starts another: at the end of each turn, a hook hands the reply to a reviewer
//! in a child session, and continues the turn with what it finds, so the writer fixes it
//! before the turn ends.
//!
//! The reviewer is an ordinary session, stored like any other, with a lineage naming the
//! writer's session and turn. Two things to keep in mind with a hook like this:
//!
//! - the writer's turn waits while the reviewer runs;
//! - a reviewer that ran the same hook would review itself: `cx.lineage()` stops it, and
//!   `rounds` stops a reviewer that is never satisfied.
//!
//! ```sh
//! MANIFATURA_MODEL=llamacpp/qwen3.5-9b cargo run --example review-hook -- "Explain what a mutex is in two sentences."
//! ```

use std::io::Write;

use manifatura::{Agent, Event, Runtime, SessionId, TurnOutcome, hook, providers};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let reviewer = Agent::new(
        "You review a short answer for factual errors and unclear wording. Reply with the \
         changes to make, in at most three bullets, or with exactly 'none' when it is fine.",
    )
    .name("reviewer");

    let writer = Agent::new("You answer briefly and precisely.").on(move |e: hook::TurnEnd, cx| {
        let reviewer = reviewer.clone();
        async move {
            // Only top-level sessions are reviewed, at most twice a turn.
            let rounds: u32 = cx.state("review.rounds").unwrap_or(0);
            if cx.lineage().is_some() || rounds >= 2 {
                cx.clear_state("review.rounds");
                return hook::Next::Done;
            }
            let review = match cx
                .child(&reviewer, SessionId::new())
                .prompt(e.message.text())
                .await
            {
                Ok(turn) => turn.wait().await,
                Err(e) => Err(e),
            };
            match review {
                Ok(TurnOutcome::Replied(review)) if review.text.trim() != "none" => {
                    eprintln!("\n[review]\n{}\n", review.text.trim());
                    cx.set_state("review.rounds", rounds + 1);
                    hook::Next::Continue(format!(
                        "A reviewer read your answer. Revise it:\n{}",
                        review.text
                    ))
                }
                _ => {
                    cx.clear_state("review.rounds");
                    hook::Next::Done
                }
            }
        }
    });

    let rt = Runtime::builder().provider(providers::from_env()?).build();
    let prompt = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let prompt = if prompt.is_empty() {
        "Explain what a mutex is in two sentences.".into()
    } else {
        prompt
    };
    let mut turn = rt.session(&writer, SessionId::new()).prompt(prompt).await?;
    while let Some(event) = turn.next_event().await {
        if let Event::TextDelta { text, .. } = event {
            print!("{text}");
            std::io::stdout().flush()?;
        }
    }
    turn.wait().await?;
    println!();
    Ok(())
}
