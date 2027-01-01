use std::sync::{Arc, Mutex};

use manifatura_actions::{self as actions, Actions, Answer};
use manifatura_core::*;
use manifatura_kit::{self as kit, compaction};
use manifatura_testing::{ScriptedProvider, reply};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

fn runtime(p: &ScriptedProvider) -> Runtime {
    Runtime::builder().provider(p.clone()).build()
}

fn text(t: &str) -> Response {
    reply(vec![Content::text(t)], StopReason::Stop)
}

fn is_summary_request(r: &ModelRequest) -> bool {
    r.system == compaction::SUMMARY_PROMPT
}

fn results(r: &ModelRequest) -> Vec<(bool, String)> {
    r.messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => Some((*is_error, output.clone())),
            _ => None,
        })
        .collect()
}

fn echo(name: &str) -> Tool {
    let n = name.to_string();
    Tool::new(name, format!("Echoes for {name}.")).run_json(
        json!({"type":"object", "properties": {"x": {"type": "string"}}}),
        move |i, _| {
            let n = n.clone();
            async move { Ok(format!("{n}: {i}")) }
        },
    )
}

#[derive(Deserialize, JsonSchema)]
struct Lookup {
    order_id: String,
}

fn lookup() -> Tool {
    Tool::new("lookup_order", "Look up an order.").run(|i: Lookup, _cx: ToolCx| async move {
        Ok(Json(json!({ "id": i.order_id, "status": "shipped" })))
    })
}

// --- Compaction ---------------------------------------------------------------------------

#[tokio::test]
async fn summarizer_sends_a_transcript_with_the_focus() {
    // A model that cannot stop reasoning summarises at its least.
    let efforts = Reasoning::Efforts(vec![Effort::Low, Effort::High]);
    let p = ScriptedProvider::new()
        .model(
            ModelInfo::new("scripted")
                .context_window(100_000)
                .max_output(8_000)
                .reasoning(efforts),
        )
        .text("1")
        .text("2")
        .with(|req| {
            assert!(is_summary_request(req));
            assert_eq!(req.reasoning, Some(Effort::Low));
            let ask = req.messages[0].text();
            assert!(ask.contains("<transcript>\n[user]\na"));
            assert!(ask.contains("Pay particular attention to: the API"));
            text("focused")
        });
    let rt = runtime(&p);
    let s = rt.session(&Agent::new("x"), SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.prompt("b").await.unwrap().wait().await.unwrap();
    let c = Arc::new(kit::Summarizer::default().keep_recent(1));
    let r = s.compact(c, Some("the API".into())).await.unwrap();
    assert!(r.summarized);
    assert!(s.history().await.unwrap()[0].text().ends_with("focused"));
}

#[tokio::test]
async fn summary_retries_only_a_cutoff_once_with_room_to_grow() {
    for (cap, first, second, attempts, succeeds) in [
        (12_000, StopReason::Length, StopReason::Stop, 2, true),
        (32_000, StopReason::Length, StopReason::Length, 2, false),
        (8_000, StopReason::Length, StopReason::Stop, 1, false),
        (32_000, StopReason::Aborted, StopReason::Stop, 1, false),
    ] {
        let p = ScriptedProvider::new()
            .model(ModelInfo::new("other").max_output(cap))
            .text("1")
            .text("2")
            .with(move |_| reply(vec![Content::text("partial")], first.clone()))
            .with(move |_| reply(vec![Content::text("complete")], second.clone()));
        let rt = runtime(&p);
        let s = rt.session(&Agent::new("x"), SessionId::new());
        for input in ["a", "b"] {
            s.prompt(input).await.unwrap().wait().await.unwrap();
        }
        let c = kit::Summarizer::default()
            .model("other")
            .keep_recent(1)
            .max_tokens(8_192)
            .retry_max_tokens(16_384)
            .record_attempts("summary.attempt");
        let result = s.compact(Arc::new(c), None).await;
        assert_eq!(result.is_ok(), succeeds);
        let requests = p.requests();
        assert_eq!(requests.len(), 2 + attempts);
        assert_eq!(requests[2].max_tokens, Some(8_192.min(cap)));
        if attempts == 2 {
            assert_eq!(requests[3], requests[2].clone().max_tokens(16_384.min(cap)));
        }
        let entries = s.entries().await.unwrap();
        let records: Vec<_> = entries
            .iter()
            .filter_map(|e| match &e.record {
                Record::Custom { kind, data } if kind == "summary.attempt" => Some(data),
                _ => None,
            })
            .collect();
        assert_eq!(records.len(), attempts);
        for (record, request) in records.iter().zip(&requests[2..]) {
            assert_eq!(record["max_tokens"], request.max_tokens.unwrap());
            assert!(record["duration_ms"].is_number());
            assert!(record["input_bytes"].is_number());
            assert!(record["usage"]["output"].is_number());
            assert_eq!(record["has_text"], true);
            assert!(!record.to_string().contains("partial"));
        }
        if attempts == 2 {
            assert_eq!(records[0]["stop"], "length");
            assert_eq!(records[1]["stop"], if succeeds { "stop" } else { "length" });
        }
        let head = s.history().await.unwrap()[0].text();
        if succeeds {
            assert!(head.ends_with("complete"));
        } else {
            assert_eq!(head, "a");
        }
    }
}

#[tokio::test]
async fn failed_attempts_record_the_cause_without_provider_text() {
    let p = ScriptedProvider::new()
        .text("one")
        .text("two")
        .with(|_| Response::error(ErrorKind::Server, "private error detail"))
        .ends_after("private partial text");
    let rt = runtime(&p);
    let s = rt.session(&Agent::new("x"), SessionId::new());
    for input in ["a", "b"] {
        s.prompt(input).await.unwrap().wait().await.unwrap();
    }
    let c = Arc::new(
        kit::Summarizer::default()
            .retry_max_tokens(8192)
            .record_attempts("attempt"),
    );
    for stop in [json!({"error": "server"}), json!("stream_ended")] {
        assert!(s.compact(c.clone(), None).await.is_err());
        let entries = s.entries().await.unwrap();
        let Record::Custom { data, .. } = &entries.last().unwrap().record else {
            panic!("missing attempt");
        };
        assert_eq!(data["stop"], stop);
        assert!(!data.to_string().contains("private"));
    }
    assert_eq!(p.requests().len(), 4);
}

#[tokio::test]
async fn a_summary_that_fails_says_why() {
    let thought = Content::Thinking {
        text: "hmm".into(),
        native: None,
    };
    let cases = [
        (
            reply(vec![thought], StopReason::Length),
            "reached its limit of 4096 output tokens before any text, spent on reasoning",
        ),
        (
            reply(vec![Content::text("half a")], StopReason::Length),
            "cut off at its limit of 4096 output tokens",
        ),
        (
            reply(vec![], StopReason::Stop),
            "stopped without writing a summary",
        ),
    ];
    for (response, why) in cases {
        let p = ScriptedProvider::new()
            .text("1")
            .text("2")
            .with(move |_| response.clone());
        let rt = runtime(&p);
        let s = rt.session(&Agent::new("x"), SessionId::new());
        s.prompt("a").await.unwrap().wait().await.unwrap();
        s.prompt("b").await.unwrap().wait().await.unwrap();
        let c = Arc::new(kit::Summarizer::default().keep_recent(1));
        let error = s.compact(c, None).await.unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
        assert_eq!(
            s.history().await.unwrap()[0].text(),
            "a",
            "nothing compacted"
        );
    }
}

/// A tool returning `size` characters, failing when the input says so.
fn sized(name: &str, size: usize, keep: bool) -> Tool {
    let t = Tool::new(name, "Returns some text.");
    let t = if keep { t.keep_results() } else { t };
    t.run_json(
        json!({"type":"object", "properties": {"fail": {"type": "boolean"}}}),
        move |i, _| async move {
            if i["fail"] == true {
                return Err(ToolError::msg("z".repeat(size)));
            }
            Ok("z".repeat(size))
        },
    )
}

fn dropped(r: &ModelRequest) -> Vec<bool> {
    results(r)
        .iter()
        .map(|(_, out)| out.starts_with("[output of "))
        .collect()
}

#[tokio::test]
async fn drop_old_results_keeps_the_current_turn_and_the_one_before() {
    let p = ScriptedProvider::new()
        .call("big", json!({}))
        .text("one")
        .call("big", json!({}))
        .text("two")
        .call("big", json!({}))
        .text("three");
    let rt = runtime(&p);
    let agent = Agent::new("x")
        .tool(sized("big", 3_000, false))
        .hooks(compaction::drop_old_results());
    let s = rt.session(&agent, SessionId::new());
    for prompt in ["a", "b", "c"] {
        s.prompt(prompt).await.unwrap().wait().await.unwrap();
    }
    let requests = p.requests();
    // The second turn still sends the first turn's result whole.
    assert_eq!(dropped(&requests[3]), [false, false]);
    // The third drops the first turn's.
    let last = requests.last().unwrap();
    assert_eq!(dropped(last), [true, false, false]);
    assert!(
        results(last)[0]
            .1
            .contains("big dropped from the context: 3000 characters")
    );
    let kept = s.history().await.unwrap();
    assert!(kept.iter().all(|m| !m.text().contains("dropped")));
}

#[tokio::test]
async fn an_old_result_with_an_image_is_dropped_however_short_its_text() {
    let p = ScriptedProvider::new()
        .call("shot", json!({}))
        .text("one")
        .text("two");
    let shot = Tool::new("shot", "Takes a screenshot.").run_json(
        json!({"type": "object"}),
        |_, _| async {
            let image = manifatura_core::Media::base64("image/png", "iVBO");
            Ok::<_, ToolError>(ToolResult::ok("shot.png").with_media(image))
        },
    );
    let agent = Agent::new("x")
        .tool(shot)
        .hooks(compaction::DropResults::default().keep_turns(0).hooks());
    let s = runtime(&p).session(&agent, SessionId::new());
    for prompt in ["a", "b"] {
        s.prompt(prompt).await.unwrap().wait().await.unwrap();
    }
    let images = |r: &ModelRequest| -> usize {
        let blocks = r.messages.iter().flat_map(|m| &m.content);
        blocks
            .map(|c| match c {
                Content::ToolResult { media, .. } => media.len(),
                _ => 0,
            })
            .sum()
    };
    let requests = p.requests();
    assert_eq!(images(&requests[1]), 1, "the turn it was returned in");
    assert_eq!(images(&requests[2]), 0, "a later one");
}

#[tokio::test]
async fn drop_old_results_keeps_short_results_errors_and_tools_that_keep_theirs() {
    let p = ScriptedProvider::new()
        .calls(&[
            ("short", json!({})),
            ("big", json!({"fail": true})),
            ("plan", json!({})),
            ("big", json!({})),
        ])
        .text("one")
        .text("two")
        .text("three");
    let rt = runtime(&p);
    let agent = Agent::new("x")
        .tool(sized("short", 900, false))
        .tool(sized("big", 3_000, false))
        .tool(sized("plan", 3_000, true))
        .hooks(compaction::DropResults::default().keep_turns(0).hooks());
    let s = rt.session(&agent, SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.prompt("b").await.unwrap().wait().await.unwrap();
    assert_eq!(
        dropped(p.requests().last().unwrap()),
        [false, false, false, true]
    );
}

#[tokio::test]
async fn summaries_skip_large_old_outputs_but_keep_errors_and_protected_results() {
    let p = ScriptedProvider::new()
        .calls(&[
            ("short", json!({})),
            ("big", json!({"fail": true})),
            ("plan", json!({})),
            ("dynamic", json!({})),
            ("big", json!({})),
        ])
        .text("one")
        .text("two")
        .with(|req| {
            let transcript = req.messages[0].text();
            assert!(transcript.contains("[short result]\nzzz"));
            assert!(transcript.contains("[big error]\nzzz"));
            assert!(transcript.contains("[plan result]\nzzz"));
            assert!(transcript.contains("[dynamic result]\nzzz"));
            assert!(!transcript.contains("[big result]\nzzz"));
            assert!(transcript.contains("[assistant called big]"));
            text("summary")
        });
    let rt = runtime(&p);
    let agent = Agent::new("x")
        .tool(sized("short", 900, false))
        .tool(sized("big", 3_000, false))
        .tool(sized("plan", 3_000, true))
        .hooks(
            Hooks::new()
                .on(|step: hook::Step, _| async move { step.tool(sized("dynamic", 3_000, true)) }),
        )
        .hooks(compaction::drop_old_results());
    let s = rt.session(&agent, SessionId::new());
    for prompt in ["a", "b"] {
        s.prompt(prompt).await.unwrap().wait().await.unwrap();
    }
    s.compact(Arc::new(kit::Summarizer::default().keep_recent(1)), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_long_turn_drops_its_own_results_in_batches() {
    let mut p = ScriptedProvider::new();
    for _ in 0..12 {
        p = p.call("big", json!({}));
    }
    let p = p.text("done");
    let rt = runtime(&p);
    // About 750 tokens a result in a 6,000-token window: past 70% after five of them, and each
    // batch goes down to 30%.
    let agent = Agent::new("x")
        .context_window(6_000)
        .tool(sized("big", 3_000, false))
        .hooks(compaction::DropResults::default().window(0.7, 0.3).hooks());
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let counts: Vec<usize> = p
        .requests()
        .iter()
        .map(|r| dropped(r).iter().filter(|d| **d).count())
        .collect();
    // Nothing until the ceiling, then a batch that holds for several steps, not one per step.
    assert_eq!(counts[..5], [0; 5], "{counts:?}");
    let changes = counts.windows(2).filter(|w| w[0] != w[1]).count();
    assert!(changes <= 3, "{counts:?}");
    assert!(counts.windows(2).all(|w| w[0] <= w[1]), "{counts:?}");
    // The newest result always goes whole.
    for r in p.requests() {
        assert!(!dropped(&r).last().copied().unwrap_or(false));
    }
}

#[tokio::test]
async fn trim_results_shrinks_old_results_in_the_request_only() {
    let big = Tool::new("big", "Returns a lot.").run_json(json!({"type":"object"}), |_, _| async {
        Ok("z".repeat(3_000))
    });
    let p = ScriptedProvider::new()
        .call("big", json!({}))
        .call("big", json!({}))
        .text("done");
    let rt = runtime(&p);
    let agent = Agent::new("x")
        .tool(big)
        .hooks(compaction::trim_results(500, 600));
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let last = results(p.requests().last().unwrap());
    assert!(last[0].1.contains("[tool output trimmed") && last[0].1.len() < 400);
    assert_eq!(last[1].1.len(), 3_000);
    let kept = s.history().await.unwrap();
    assert!(kept.iter().all(|m| !m.text().contains("trimmed")));
}

#[tokio::test]
async fn trim_results_leaves_tools_that_keep_their_results_whole() {
    let tool = |name: &str, keep: bool| {
        let t = Tool::new(name, "Returns a lot.");
        let t = if keep { t.keep_results() } else { t };
        t.run_json(json!({"type":"object"}), |_, _| async {
            Ok("z".repeat(3_000))
        })
    };
    let p = ScriptedProvider::new()
        .call("plan", json!({}))
        .call("big", json!({}))
        .call("big", json!({}))
        .text("done");
    let rt = runtime(&p);
    let agent = Agent::new("x")
        .tool(tool("plan", true))
        .tool(tool("big", false))
        .hooks(compaction::trim_results(500, 600));
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let last = results(p.requests().last().unwrap());
    assert_eq!(last[0].1.len(), 3_000, "the plan is kept");
    assert!(last[1].1.contains("[tool output trimmed"));
}

#[tokio::test]
async fn on_overflow_compacts_once_per_turn() {
    let overflow = || Response::error(ErrorKind::ContextOverflow, "too long");
    let p = ScriptedProvider::new()
        .text("one")
        .text("two")
        .respond(overflow())
        .with(|req| {
            assert!(is_summary_request(req));
            text("S")
        })
        .text("three")
        .respond(overflow())
        .with(|_| text("S2"))
        .respond(overflow());
    let rt = runtime(&p);
    let c = Arc::new(kit::Summarizer::default().keep_recent(1));
    let agent = Agent::new("x").hooks(compaction::on_overflow(c));
    let s = rt.session(&agent, SessionId::new());
    for m in ["a", "b"] {
        s.prompt(m).await.unwrap().wait().await.unwrap();
    }
    assert_eq!(
        s.prompt("c")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_reply()
            .unwrap()
            .text,
        "three"
    );
    let last = p.requests()[4].clone();
    assert!(last.messages[0].text().ends_with("S"));
    // A second overflow in the same turn fails it rather than compacting again.
    let r = s.prompt("d").await.unwrap().wait().await;
    assert!(
        matches!(&r, Err(Error::Model(e)) if e.message == "too long"),
        "{r:?}"
    );
    assert_eq!(p.requests().len(), 8);
}

#[tokio::test]
async fn auto_waits_for_the_next_request_even_after_reopening() {
    let p = ScriptedProvider::new()
        .text("started")
        .with(|_| {
            let mut answer = text("finished");
            answer.usage.input = 228_477;
            answer.usage.output = 6_751;
            answer
        })
        .with(|req| {
            assert!(is_summary_request(req));
            text("prior work")
        })
        .with(|req| {
            assert!(req.messages[0].text().ends_with("prior work"));
            assert_eq!(req.messages.last().unwrap().text(), "continue");
            text("done")
        });
    let rt = runtime(&p);
    let agent = Agent::new("x")
        .context_window(272_000)
        .estimator(kit::tokens::Chars)
        .hooks(compaction::auto(
            0.85,
            Arc::new(kit::Summarizer::default().keep_recent(1)),
        ));
    let id = SessionId::new();
    let s = rt.session(&agent, id.clone());
    s.prompt("start").await.unwrap().wait().await.unwrap();
    s.prompt("finish").await.unwrap().wait().await.unwrap();
    assert_eq!(p.requests().len(), 2);
    drop(s);
    let s = rt.session(&agent, id);
    s.prompt("continue").await.unwrap().wait().await.unwrap();
    assert_eq!(p.requests().len(), 4);
}

/// Opt-in automatic compaction (the M3 exit test): 200 tool-using turns against a 16k window
/// with the small summariser stay within it.
#[tokio::test]
async fn two_hundred_turns_stay_within_the_window_with_auto() {
    const WINDOW: u32 = 16_000;
    let out = Tool::new("out", "Prints output.").run_json(json!({"type":"object"}), |_, _| async {
        Ok("log line\n".repeat(300))
    });
    let p = ScriptedProvider::new().fallback(|req| {
        if is_summary_request(req) {
            return text(&"Summary of earlier work. ".repeat(40));
        }
        match req.messages.last().unwrap().role {
            Role::Tool => text(&"Done with that step. ".repeat(20)),
            _ => reply(
                vec![Content::ToolCall {
                    id: new_id(),
                    name: "out".into(),
                    input: json!({}),
                }],
                StopReason::ToolUse,
            ),
        }
    });
    let rt = runtime(&p);
    let agent = Agent::new("x")
        .tool(out)
        .context_window(WINDOW)
        // The scripted provider reports no usage: context use is all estimated.
        .estimator(kit::tokens::Chars)
        .hooks(compaction::trim_results(6_000, 600))
        .hooks(compaction::auto(0.7, Arc::new(kit::Summarizer::small())));
    let s = rt.session(&agent, SessionId::new());
    let mut summaries = 0;
    for i in 0..200 {
        let mut turn = s
            .prompt(format!("Task {i}: run the tool and report."))
            .await
            .unwrap();
        while let Some(e) = turn.next_event().await {
            if let Event::StepStarted { context_tokens, .. } = e {
                assert!(
                    context_tokens < u64::from(WINDOW),
                    "turn {i}: {context_tokens}"
                );
            }
            if let Event::Compacted { .. } = e {
                summaries += 1;
            }
        }
        turn.wait().await.unwrap();
    }
    assert!(summaries > 0);
    let biggest = p
        .requests()
        .iter()
        .map(|r| {
            r.system.len()
                + r.messages
                    .iter()
                    .map(|m| serde_json::to_string(m).unwrap().len())
                    .sum::<usize>()
        })
        .max()
        .unwrap();
    // Even counting raw JSON bytes (more than the model sees), requests stay well inside.
    assert!(biggest / 3 < WINDOW as usize, "{biggest} bytes");
}

// --- Catalog ------------------------------------------------------------------------------

#[tokio::test]
async fn catalog_searches_and_unwraps_calls_so_approvals_see_the_real_tool() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a2 = asked.clone();
    let agent = Agent::new("x")
        .tool(echo("github__create_issue").with_deferred(true))
        .tool(echo("calendar__add_event").with_deferred(true))
        .tool(echo("shown"))
        .hooks(kit::catalog())
        .hooks(actions::ask(["github__create_issue"]));
    let p = ScriptedProvider::new()
        .call(kit::SEARCH_TOOL, json!({ "query": "create an issue" }))
        .call(
            kit::CALL_TOOL,
            json!({ "name": "github__create_issue", "input": { "x": "bug" } }),
        )
        .call(kit::CALL_TOOL, json!({ "name": kit::CALL_TOOL }))
        .text("filed");
    let rt = Runtime::builder()
        .provider(kit::CatalogProvider::new(p.clone()))
        .runner(Actions::new().on_approval(move |r: actions::Request| {
            a2.lock().unwrap().push(r.action.name);
            async { Answer::Allow }
        }))
        .build();
    rt.session(&agent, SessionId::new())
        .prompt("file a bug")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let reqs = p.requests();
    let offered: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(offered, ["shown", kit::SEARCH_TOOL, kit::CALL_TOOL]);
    let search = &reqs[0].tools[1].description;
    assert!(search.contains("calendar (1 tool)") && search.contains("github (1 tool)"));
    let r = results(reqs.last().unwrap());
    assert!(r[0].1.starts_with("github__create_issue"), "{}", r[0].1);
    assert_eq!(r[1], (false, r#"github__create_issue: {"x":"bug"}"#.into()));
    assert!(r[2].0 && r[2].1.contains("cannot run"));
    assert_eq!(*asked.lock().unwrap(), ["github__create_issue"]);
    // The model is sent the call as it made it; the session keeps the real one.
    let sent: Vec<(String, serde_json::Value)> = reqs
        .last()
        .unwrap()
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|c| match c {
            Content::ToolCall { name, input, .. } => Some((name.clone(), input.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        sent[1],
        (
            kit::CALL_TOOL.to_string(),
            json!({ "name": "github__create_issue", "input": { "x": "bug" } })
        )
    );
}

#[tokio::test]
async fn the_catalog_provider_names_the_real_tool_in_events_and_the_session() {
    let agent = Agent::new("x")
        .tool(echo("github__create_issue").with_deferred(true))
        .hooks(kit::catalog());
    let p = ScriptedProvider::new()
        .call(
            kit::CALL_TOOL,
            json!({ "name": "github__create_issue", "input": { "x": "bug" } }),
        )
        .text("filed");
    let rt = Runtime::builder()
        .provider(kit::CatalogProvider::new(p.clone()))
        .build();
    let s = rt.session(&agent, SessionId::new());
    let mut turn = s.prompt("file a bug").await.unwrap();
    let mut started = Vec::new();
    while let Some(event) = turn.next_event().await {
        if let Event::ActionStarted { name, input, .. } = event {
            started.push((name, input));
        }
    }
    turn.wait().await.unwrap();
    assert_eq!(
        started,
        [("github__create_issue".to_string(), json!({ "x": "bug" }))]
    );
    let history = s.history().await.unwrap();
    assert!(
        history
            .iter()
            .flat_map(|m| &m.content)
            .any(|c| matches!(c, Content::ToolCall { name, .. } if name == "github__create_issue"))
    );
}

#[tokio::test]
async fn the_catalog_without_its_provider_stops_the_turn() {
    let agent = Agent::new("x")
        .tool(echo("github__create_issue").with_deferred(true))
        .hooks(kit::catalog());
    let p = ScriptedProvider::new()
        .call(
            kit::CALL_TOOL,
            json!({ "name": "github__create_issue", "input": {} }),
        )
        .text("filed");
    let err = runtime(&p)
        .session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await;
    assert!(
        matches!(&err, Err(Error::Stopped(s)) if s.kind == "no_catalog_provider"),
        "{err:?}"
    );
}

#[tokio::test]
async fn the_catalog_says_what_each_described_namespace_reaches() {
    let connected = Arc::new(Mutex::new(true));
    let live = connected.clone();
    let agent = Agent::new("x")
        .tool(echo("tracker__get_issue").with_deferred(true))
        .tool(echo("tracker__search").with_deferred(true))
        .tool(echo("calendar__add_event").with_deferred(true))
        .hooks(kit::catalog_with(move |ns| {
            (ns == "tracker" && *live.lock().unwrap())
                .then(|| "Issues and docs at tracker.example.com".to_owned())
        }));
    let p = ScriptedProvider::new().text("one").text("two");
    let rt = runtime(&p);
    let session = rt.session(&agent, SessionId::new());
    session.prompt("go").await.unwrap().wait().await.unwrap();
    *connected.lock().unwrap() = false;
    session.prompt("again").await.unwrap().wait().await.unwrap();
    let reqs = p.requests();
    let search = |i: usize| {
        reqs[i]
            .tools
            .iter()
            .find(|t| t.name == kit::SEARCH_TOOL)
            .unwrap()
            .description
            .clone()
    };
    assert!(
        search(0).contains(
            "Catalog: calendar (1 tool); tracker (2 tools): Issues and docs at tracker.example.com."
        ),
        "{}",
        search(0)
    );
    assert!(
        search(1).contains("Catalog: calendar (1 tool), tracker (2 tools)."),
        "descriptions follow what describe says now: {}",
        search(1)
    );
}

#[tokio::test]
async fn without_deferred_tools_the_catalog_adds_nothing() {
    let p = ScriptedProvider::new().text("ok");
    let agent = Agent::new("x")
        .tool(echo("a"))
        .hooks(kit::catalog())
        .hooks(kit::catalog());
    runtime(&p)
        .session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(p.requests()[0].tools.len(), 1);
}

#[tokio::test]
async fn repair_wraps_a_bare_value_for_a_one_field_tool() {
    let p = ScriptedProvider::new()
        .call("lookup_order", json!(42))
        .text("ok");
    let agent = Agent::new("x").tool(lookup()).hooks(kit::repair());
    runtime(&p)
        .session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let (err, out) = results(&p.requests()[1]).pop().unwrap();
    assert!(!err && out.contains("\"42\""), "{out}");
}

// --- System delta -------------------------------------------------------------------------

#[tokio::test]
async fn system_delta_keeps_the_prompt_and_notes_changes() {
    let escalate = Tool::new("escalate", "Escalate.").run_json(
        json!({"type":"object"}),
        |_, cx: ToolCx| async move {
            cx.set_state("escalated", true);
            Ok("escalated")
        },
    );
    let refund = echo("refund");
    let agent = Agent::new("Support.")
        .tool(escalate)
        .on(move |e: hook::Step, cx| {
            let refund = refund.clone();
            async move {
                if cx.state::<bool>("escalated").unwrap_or(false) {
                    let mut e = e.tool(&refund);
                    e.instructions = "Support, escalated.".into();
                    e
                } else {
                    e
                }
            }
        })
        .hooks(kit::system_delta());
    let p = ScriptedProvider::new()
        .call("escalate", json!({}))
        .call("refund", json!({}))
        .text("Refunded.");
    let rt = runtime(&p);
    let s = rt.session(&agent, SessionId::from("d"));
    s.prompt("refund me").await.unwrap().wait().await.unwrap();

    let reqs = p.requests();
    assert!(reqs.iter().all(|r| r.system == "Support."));
    let note = reqs[1].messages.last().unwrap();
    assert_eq!(note.role, Role::System);
    assert!(
        note.text()
            .contains("They now read:\n\nSupport, escalated.")
    );
    assert!(note.text().contains("Tools now available: refund."));
    // No change on the third step, so no further note.
    let notes = |r: &ModelRequest| r.messages.iter().filter(|m| m.role == Role::System).count();
    assert_eq!(notes(&reqs[2]), 1);

    // A reopened session continues from what was declared.
    let p2 = ScriptedProvider::new().text("ok");
    let rt2 = Runtime::builder()
        .provider(p2.clone())
        .store(rt.store().clone())
        .build();
    rt2.session(&agent, SessionId::from("d"))
        .prompt("again")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(p2.requests()[0].system, "Support.");
    assert_eq!(notes(&p2.requests()[0]), 1);
}

#[tokio::test]
async fn a_session_is_named_by_a_model_or_by_its_first_line() {
    let p = ScriptedProvider::new().text("\"Fix the login redirect.\"");
    let rt = runtime(&p);
    let session = rt.session(&Agent::new("You help."), SessionId::from("titled"));
    let titler = kit::Titler::new().model("small");
    let title = titler
        .label(&session, "the login page sends me back to /home, fix it")
        .await
        .unwrap();
    assert_eq!(
        title,
        kit::Title::Generated("Fix the login redirect".into())
    );
    assert_eq!(session.status().label.as_deref(), Some(title.text()));
    let request = &p.requests()[0];
    assert_eq!(request.model, "small");
    assert_eq!(request.system, kit::title::title_prompt(36));
    assert!(request.system.contains("at most 36 characters"));
    let listed = rt.store().list().await.unwrap();
    assert_eq!(listed[0].label.as_deref(), Some("Fix the login redirect"));

    // A model that fails leaves the request's first line.
    let p = ScriptedProvider::new().respond(reply(Vec::new(), StopReason::Stop));
    let rt = runtime(&p);
    let session = rt.session(&Agent::new("You help."), SessionId::from("untitled"));
    let title = kit::Titler::new()
        .max_chars(20)
        .label(&session, "\n why is CI red?\nlogs follow")
        .await
        .unwrap();
    assert!(
        matches!(&title, kit::Title::FirstLine { title, .. } if title == "why is CI red?"),
        "{title:?}"
    );
    assert!(p.requests()[0].system.contains("at most 20 characters"));
}

fn quick_retry() -> kit::Retry {
    kit::Retry::default().backoff(
        std::time::Duration::from_millis(1),
        std::time::Duration::from_millis(50),
    )
}

#[tokio::test]
async fn retry_retries_a_passing_failure() {
    let p = ScriptedProvider::new()
        .respond(Response::error(ErrorKind::Server, "overloaded"))
        .respond(Response::error(ErrorKind::Network, "connection reset"))
        .respond(text("ok"));
    let s = runtime(&p).session(
        &Agent::new("x").hooks(quick_retry().hooks()),
        SessionId::new(),
    );
    let r = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(r.text, "ok");
    assert_eq!(p.requests().len(), 3);
}

#[tokio::test]
async fn retry_gives_up_after_its_attempts_and_leaves_other_failures_alone() {
    let p =
        ScriptedProvider::new().fallback(|_| Response::error(ErrorKind::RateLimited, "slow down"));
    let agent = Agent::new("x").hooks(quick_retry().attempts(2).hooks());
    let s = runtime(&p).session(&agent, SessionId::new());
    let r = s.prompt("go").await.unwrap().wait().await;
    assert!(
        matches!(&r, Err(Error::Model(e)) if e.kind == ErrorKind::RateLimited),
        "{r:?}"
    );
    assert_eq!(p.requests().len(), 3);

    let p = ScriptedProvider::new().fallback(|_| Response::error(ErrorKind::Auth, "bad key"));
    let s = runtime(&p).session(&Agent::new("x").hooks(kit::retry()), SessionId::new());
    assert!(s.prompt("go").await.unwrap().wait().await.is_err());
    assert_eq!(p.requests().len(), 1);
}

#[tokio::test]
async fn an_abort_during_the_wait_ends_the_turn_as_aborted() {
    let p = ScriptedProvider::new().fallback(|_| Response::error(ErrorKind::Server, "down"));
    let agent = Agent::new("x").hooks(
        kit::Retry::default()
            .backoff(
                std::time::Duration::from_secs(600),
                std::time::Duration::from_secs(600),
            )
            .hooks(),
    );
    let s = runtime(&p).session(&agent, SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    let abort = turn.abort_handle();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        abort.abort();
    });
    let r = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while turn.next_event().await.is_some() {}
        turn.wait().await
    })
    .await
    .expect("the abort ended the wait");
    assert!(matches!(r, Err(Error::Aborted)), "{r:?}");
    assert_eq!(p.requests().len(), 1);
}

fn failed_asking(wait: std::time::Duration) -> Response {
    Response::failed(ProviderError::new(ErrorKind::RateLimited, "slow down").retry_after(wait))
}

#[tokio::test]
async fn retry_honours_the_wait_the_provider_asked_for_up_to_max() {
    let p = ScriptedProvider::new()
        .respond(failed_asking(std::time::Duration::from_millis(5)))
        .respond(text("ok"));
    let agent = Agent::new("x").hooks(quick_retry().hooks());
    let s = runtime(&p).session(&agent, SessionId::new());
    assert_eq!(
        s.prompt("go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_reply()
            .unwrap()
            .text,
        "ok"
    );

    // A wait longer than `max` is not waited for: the turn fails.
    let p = ScriptedProvider::new().respond(failed_asking(std::time::Duration::from_secs(3600)));
    let s = runtime(&p).session(&agent, SessionId::new());
    assert!(s.prompt("go").await.unwrap().wait().await.is_err());
    assert_eq!(p.requests().len(), 1);
}

// --- max_steps ------------------------------------------------------------------------------

/// A tool that answers once `gate` lets it.
fn gated(gate: Arc<tokio::sync::Notify>) -> Tool {
    Tool::new("wait", "waits").run_json(json!({"type":"object"}), move |_, _| {
        let g = gate.clone();
        async move {
            g.notified().await;
            Ok("waited")
        }
    })
}

fn stopped_at(r: &Result<TurnOutcome, Error>, limit: usize) -> bool {
    matches!(r, Err(Error::Stopped(s)) if s.kind == "max_steps" && s.data == json!({ "limit": limit }))
}

#[tokio::test]
async fn max_steps_stops_the_turn_before_the_call_past_the_limit() {
    let p = ScriptedProvider::new()
        .call("echo", json!({}))
        .call("echo", json!({}))
        .text("never");
    let agent = Agent::new("x").tool(echo("echo")).hooks(kit::max_steps(2));
    let s = runtime(&p).session(&agent, SessionId::new());
    let r = s.prompt("go").await.unwrap().wait().await;
    assert!(stopped_at(&r, 2), "{r:?}");
    assert_eq!(p.requests().len(), 2);

    // The next prompt starts the count again.
    let p = ScriptedProvider::new()
        .call("echo", json!({}))
        .text("one")
        .call("echo", json!({}))
        .text("two");
    let s = runtime(&p).session(&agent, SessionId::new());
    for want in ["one", "two"] {
        let r = s
            .prompt("go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_reply()
            .unwrap();
        assert_eq!(r.text, want);
    }
}

#[tokio::test]
async fn a_persons_steer_starts_the_step_count_again_and_a_hooks_does_not() {
    // max_steps 2: the prompt's turn makes two calls, a steer after the second lets it go on.
    let gate = Arc::new(tokio::sync::Notify::new());
    let p = ScriptedProvider::new()
        .call("wait", json!({}))
        .call("wait", json!({}))
        .text("done");
    let agent = Agent::new("x")
        .tool(gated(gate.clone()))
        .hooks(kit::max_steps(2));
    let s = runtime(&p).session(&agent, SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    let mut started = 0;
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::ActionStarted { .. }) {
            started += 1;
            if started == 2 {
                s.steer("keep going").unwrap();
            }
            gate.notify_one();
        }
    }
    assert_eq!(
        turn.wait().await.unwrap().into_reply().unwrap().text,
        "done"
    );

    // The same through `HookCx::steer`: the turn stops at the limit.
    let gate = Arc::new(tokio::sync::Notify::new());
    let p = ScriptedProvider::new()
        .call("wait", json!({}))
        .call("wait", json!({}))
        .text("done");
    let agent = Agent::new("x")
        .tool(gated(gate.clone()))
        .hooks(kit::max_steps(2))
        .on(|_: hook::StepEnd, cx: HookCx| async move {
            if cx.step() == Some(2) {
                cx.steer("keep going");
            }
        });
    let s = runtime(&p).session(&agent, SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::ActionStarted { .. }) {
            gate.notify_one();
        }
    }
    let r = turn.wait().await;
    assert!(stopped_at(&r, 2), "{r:?}");
}

#[tokio::test]
async fn max_steps_bounds_a_hook_that_always_retries() {
    // Each attempt streams some text before it fails; none of it is recorded.
    let p = ScriptedProvider::new().fallback(|_| {
        let mut r = Response::error(ErrorKind::Server, "down");
        r.message = Message::new(Role::Assistant, vec![Content::text("partial")]);
        r
    });
    let agent = Agent::new("x")
        .hooks(kit::max_steps(9))
        .on(|_: hook::ModelError, _cx| async { hook::Recover::Retry });
    let s = runtime(&p).session(&agent, SessionId::new());
    let r = s.prompt("go").await.unwrap().wait().await;
    assert!(stopped_at(&r, 9), "{r:?}");
    assert_eq!(p.requests().len(), 9);
    let history: Vec<String> = s
        .history()
        .await
        .unwrap()
        .iter()
        .map(Message::text)
        .collect();
    assert_eq!(history, ["go"]);
}

#[tokio::test]
async fn max_steps_counts_each_session_on_its_own_and_forgets_a_finished_turn() {
    let steps = kit::MaxSteps::new(3);
    let p = ScriptedProvider::new()
        .call("echo", json!({}))
        .text("a")
        .call("echo", json!({}))
        .text("b");
    let agent = Agent::new("x").tool(echo("echo")).hooks(steps.hooks());
    let rt = runtime(&p);
    let (one, two) = (
        rt.session(&agent, SessionId::from("one")),
        rt.session(&agent, SessionId::from("two")),
    );
    one.prompt("go").await.unwrap().wait().await.unwrap();
    two.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(steps.count(one.id()), 0);
    assert_eq!(steps.count(two.id()), 0);
    assert_eq!(steps.limit(), 3);
}

#[tokio::test]
async fn failed_calls_are_worded_and_a_tools_own_results_pass() {
    let p = ScriptedProvider::new()
        .respond(reply(
            vec![
                Content::ToolCall {
                    id: "1".into(),
                    name: "missing".into(),
                    input: json!({}),
                },
                Content::ToolCall {
                    id: "2".into(),
                    name: "denied".into(),
                    input: json!({}),
                },
                Content::ToolCall {
                    id: "3".into(),
                    name: "denied".into(),
                    input: json!({"x": "why"}),
                },
                Content::ToolCall {
                    id: "4".into(),
                    name: "fine".into(),
                    input: json!({}),
                },
            ],
            StopReason::ToolUse,
        ))
        .text("Done.");
    let agent = Agent::new("x")
        .tools([echo("denied"), echo("fine")])
        .hooks(Hooks::new().on(|e: actions::Authorize, _| async move {
            match (e.action.name.as_str(), e.action.input["x"].as_str()) {
                ("denied", reason) => actions::Authorization::Deny(reason.unwrap_or("").into()),
                _ => actions::Authorization::Allow,
            }
        }))
        .hooks(kit::tool_failures());
    let rt = Runtime::builder()
        .provider(p.clone())
        .runner(Actions::new())
        .build();
    let s = rt.session(&agent, SessionId::from("s"));
    s.prompt("Go").await.unwrap().wait().await.unwrap();
    assert_eq!(
        results(&p.requests()[1]),
        [
            (
                true,
                "unknown tool `missing`; the tools are: denied, fine".into()
            ),
            (true, "this call was denied".into()),
            (true, "why".into()),
            (false, "fine: {}".into()),
        ]
    );
}

// --- Cut-off replies ------------------------------------------------------------------------

#[tokio::test]
async fn a_reply_cut_off_at_the_output_limit_continues_the_turn() {
    let thought = Content::Thinking {
        text: "halfway".into(),
        native: None,
    };
    let p = ScriptedProvider::new()
        .respond(reply(vec![thought], StopReason::Length))
        .with(|req| {
            assert_eq!(req.messages.last().unwrap().text(), "go on");
            text("done")
        })
        .text("second turn");
    let rt = runtime(&p);
    let agent = Agent::new("x").hooks(kit::continue_cut_off("go on"));
    let s = rt.session(&agent, SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    assert_eq!(p.requests().len(), 2, "continued once");
    // A reply that finished ends its turn.
    s.prompt("b").await.unwrap().wait().await.unwrap();
    assert_eq!(p.requests().len(), 3);
}
