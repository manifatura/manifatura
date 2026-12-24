//! How rho keeps a long coding session going.
use std::sync::Arc;

use manifatura::Hooks;
use manifatura::hook::{BeforeCompact, CompactDecision};
use manifatura::kit::{Summarizer, compaction};

const ATTEMPT: &str = "rho.compaction_attempt";
const FOCUS: &str = "Keep relevant file paths, commits, uncommitted work, test results, \
blockers and the next authorised action. Aim for 2,000–4,000 tokens for long sessions, \
less when possible.";

pub(super) fn hooks() -> Hooks {
    let summarizer = Arc::new(
        Summarizer::default()
            .max_tokens(8_192)
            .retry_max_tokens(16_384)
            .record_attempts(ATTEMPT),
    );
    compaction::drop_old_results()
        .on(|mut e: BeforeCompact, _| async move {
            e.plan.focus.get_or_insert_with(|| FOCUS.into());
            CompactDecision::Proceed(e)
        })
        .and(compaction::auto(0.85, summarizer.clone()))
        .and(compaction::on_overflow(summarizer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::{
        Agent, Content, Record, Runtime, SessionId, StopReason,
        testing::{ScriptedProvider, reply},
    };

    #[tokio::test]
    async fn a_long_session_retries_a_cutoff_and_saves_both_attempts() {
        let p = ScriptedProvider::new()
            .text("first step")
            .with(|_| {
                let mut r = reply(vec![Content::text("finished")], StopReason::Stop);
                r.usage.input = 228_477;
                r.usage.output = 6_751;
                r
            })
            .with(|req| {
                assert_eq!(req.max_tokens, Some(8_192));
                assert!(req.messages[0].text().contains(FOCUS));
                reply(vec![Content::text("partial")], StopReason::Length)
            })
            .with(|req| {
                assert_eq!(req.max_tokens, Some(16_384));
                reply(vec![Content::text("handoff")], StopReason::Stop)
            })
            .with(|req| {
                assert!(req.messages[0].text().ends_with("handoff"));
                assert_eq!(req.messages.last().unwrap().text(), "continue");
                reply(vec![Content::text("done")], StopReason::Stop)
            });
        let rt = Runtime::builder().provider(p.clone()).build();
        let agent = Agent::new("x")
            .context_window(272_000)
            .estimator(manifatura::kit::tokens::Chars)
            .hooks(hooks());
        let s = rt.session(&agent, SessionId::new());
        for prompt in ["start", "finish", "continue"] {
            s.prompt(prompt).await.unwrap().wait().await.unwrap();
        }
        assert_eq!(p.requests().len(), 5);
        let entries = s.entries().await.unwrap();
        let stops: Vec<_> = entries
            .iter()
            .filter_map(|e| match &e.record {
                Record::Custom { kind, data } if kind == ATTEMPT => data["stop"].as_str(),
                _ => None,
            })
            .collect();
        assert_eq!(stops, ["length", "stop"]);
    }
}
