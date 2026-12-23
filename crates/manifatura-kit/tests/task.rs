//! The `task` tool with a scripted model: what the child is sent, what comes back, and what
//! the parent and child share.

use std::sync::{Arc, Mutex};

use manifatura_core::*;
use manifatura_kit::agents::{Definition, keep_tools};
use manifatura_kit::task::{Subagent, TASK_TOOL, Task, budget};
use manifatura_testing::ScriptedProvider;
use serde_json::{Value, json};

/// A tool that marks `approval.grep` as always allowed, as an approval hook would.
fn grant() -> Tool {
    Tool::new("grant", "Grants grep.").run_json(
        json!({"type": "object"}),
        |_input: Value, cx: ToolCx| async move {
            cx.set_state("approval.grep", true);
            Ok::<_, ToolError>("granted".to_string())
        },
    )
}

fn explore() -> Subagent {
    Subagent::new("explore", "Reads code to answer one question.")
        .brief("You explore for another agent.")
}

/// [`explore`] with a step budget of `n`.
fn explore_within(n: usize) -> Subagent {
    explore().agent(move |parent| parent.hooks(budget(n)))
}

/// The output of every tool result in `messages`, joined.
fn results(messages: &[Message]) -> String {
    let mut out = Vec::new();
    for m in messages {
        for c in &m.content {
            if let Content::ToolResult { output, .. } = c {
                out.push(output.clone());
            }
        }
    }
    out.join("\n")
}

async fn child_ids(rt: &Runtime) -> Vec<SessionId> {
    let mut ids: Vec<SessionId> = rt
        .store()
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    ids.retain(|id| id.as_str().contains(".explore-"));
    ids
}

#[tokio::test]
async fn a_child_like_its_parent_sends_the_same_prompt_and_reports_back() {
    let provider = ScriptedProvider::new()
        .call(
            TASK_TOOL,
            json!({"agent": "explore", "description": "find main", "prompt": "Where is main?"}),
        )
        .text("main is in src/main.rs:1")
        .text("It is in src/main.rs.");
    let tools = vec![grant(), Task::new([explore()]).tool()];
    let agent = Agent::new("You are a coding agent.")
        .name("app")
        .tools(tools);
    let rt = Runtime::builder().provider(provider.clone()).build();
    let session = rt.session(&agent, SessionId::from("top"));
    let reply = session
        .prompt("Find main")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "It is in src/main.rs.");

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let (parent_req, child_req) = (&requests[0], &requests[1]);
    // The same system prompt and tool declarations, so a prompt cache serves the child too.
    assert_eq!(child_req.system, parent_req.system);
    assert_eq!(child_req.tools, parent_req.tools);
    // None of the parent's conversation: only the brief and the task.
    assert_eq!(child_req.messages.len(), 1);
    assert_eq!(
        child_req.messages[0].text(),
        "You explore for another agent.\n\nWhere is main?"
    );

    // The report is the task's result.
    let history = session.history().await.unwrap();
    let result = results(&history);
    assert_eq!(result, "main is in src/main.rs:1");

    // The child is a session of its own, named after the subagent and linked to its parent.
    let ids = child_ids(&rt).await;
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert!(ids[0].as_str().starts_with("top.explore-"));
    let entries = rt.store().load(&ids[0]).await.unwrap();
    let link = lineage(&entries).unwrap();
    assert_eq!(link.parent, SessionId::from("top"));
    assert!(matches!(&link.origin, Origin::Tool { call } if !call.is_empty()));
    assert!(
        entries
            .iter()
            .any(|e| matches!(&e.record, Record::Header { agent, .. } if agent == "explore"))
    );
    // The lineage is the only record of where it came from.
    assert!(
        !entries
            .iter()
            .any(|e| matches!(&e.record, Record::Custom { .. }))
    );
    let top = rt.store().load(&SessionId::from("top")).await.unwrap();
    assert!(lineage(&top).is_none());
}

#[test]
fn access_is_not_a_definition_key() {
    let error =
        Definition::parse("---\nname: reviewer\ndescription: Review\naccess: read_only\n---\n")
            .unwrap_err();
    assert!(error.contains("access"), "{error}");
}

#[tokio::test]
async fn every_session_of_a_tree_names_the_same_root() {
    let roots = Arc::new(Mutex::new(Vec::new()));
    let seen = roots.clone();
    let nested = Subagent::new("nested", "Nests.").agent(move |parent| {
        let seen = seen.clone();
        parent.on(move |_: hook::TurnStart, cx| {
            seen.lock().unwrap().push(cx.root().as_str().to_owned());
            async {}
        })
    });
    let provider = ScriptedProvider::new()
        .call(TASK_TOOL, json!({"agent": "nested", "prompt": "Go down"}))
        .call(TASK_TOOL, json!({"agent": "nested", "prompt": "Further"}))
        .text("Bottom.")
        .text("Middle.")
        .text("Top.");
    let agent = Agent::new("x").tools([Task::new([nested]).max_depth(2).tool()]);
    let rt = Runtime::builder().provider(provider).build();
    let session = rt.session(&agent, SessionId::from("top"));
    session.prompt("Go").await.unwrap().wait().await.unwrap();
    // The grandchild is built from the child's agent, which already records: it records twice.
    let roots = roots.lock().unwrap();
    assert!(
        roots.len() >= 2 && roots.iter().all(|r| r == "top"),
        "{roots:?}"
    );
}

#[tokio::test]
async fn a_child_cannot_start_a_subagent_past_the_depth_limit() {
    let provider = ScriptedProvider::new()
        .call(
            TASK_TOOL,
            json!({"agent": "explore", "prompt": "Look around"}),
        )
        .call(
            TASK_TOOL,
            json!({"agent": "explore", "prompt": "Look deeper"}),
        )
        .text("I looked myself.")
        .text("Done.");
    let agent = Agent::new("x").tools([Task::new([explore()]).tool()]);
    let rt = Runtime::builder().provider(provider.clone()).build();
    let session = rt.session(&agent, SessionId::from("top"));
    session.prompt("Go").await.unwrap().wait().await.unwrap();

    // The child's own task call was refused, and it went on by itself.
    let child_turn = &provider.requests()[2];
    let refused = results(&child_turn.messages);
    assert!(
        refused.contains("cannot start another subagent"),
        "{refused}"
    );
    assert_eq!(child_ids(&rt).await.len(), 1);
    let child = rt.session(&agent, child_ids(&rt).await.remove(0));
    let lineage = child.lineage().await.unwrap().unwrap();
    assert_eq!(lineage.depth, 1);
    assert!(matches!(lineage.origin, Origin::Tool { .. }));
}

#[tokio::test]
async fn approvals_are_shared_both_ways() {
    let provider = ScriptedProvider::new()
        .call(
            TASK_TOOL,
            json!({"agent": "explore", "prompt": "Grant grep"}),
        )
        .call("grant", json!({}))
        .text("Granted.")
        .text("Done.");
    let agent = Agent::new("x").tools([grant(), Task::new([explore()]).tool()]);
    let rt = Runtime::builder().provider(provider).build();
    let session = rt.session(&agent, SessionId::from("top"));
    session.set_state("approval.read", true).await.unwrap();
    session.set_state("other", 1).await.unwrap();
    session.prompt("Go").await.unwrap().wait().await.unwrap();

    // What the child granted holds in the parent.
    assert_eq!(
        session.state::<bool>("approval.grep").await.unwrap(),
        Some(true)
    );
    // The parent's approvals reached the child, and nothing else did.
    let child = rt.session(&agent, child_ids(&rt).await.remove(0));
    assert_eq!(
        child.state::<bool>("approval.read").await.unwrap(),
        Some(true)
    );
    assert_eq!(child.state::<u32>("other").await.unwrap(), None);
}

#[tokio::test]
async fn a_child_that_runs_out_of_steps_reports_what_it_had() {
    let provider = ScriptedProvider::new()
        .call(
            TASK_TOOL,
            json!({"agent": "explore", "prompt": "Grant grep"}),
        )
        .respond(manifatura_testing::reply(
            vec![
                Content::text("Halfway there."),
                Content::ToolCall {
                    id: "c".into(),
                    name: "grant".into(),
                    input: json!({}),
                },
            ],
            StopReason::ToolUse,
        ))
        .text("Done.");
    let sub = explore_within(1);
    let agent = Agent::new("x").tools([grant(), Task::new([sub]).tool()]);
    let rt = Runtime::builder().provider(provider).build();
    let session = rt.session(&agent, SessionId::from("top"));
    session.prompt("Go").await.unwrap().wait().await.unwrap();
    let history = session.history().await.unwrap();
    let text = results(&history);
    assert!(
        text.contains("stopped before finishing") && text.contains("Halfway there."),
        "{text}"
    );
}

#[tokio::test]
async fn a_subagent_of_its_own_runs_its_agent_and_events_are_observed() {
    let provider = ScriptedProvider::new()
        .call(
            TASK_TOOL,
            json!({"agent": "reviewer", "prompt": "Review it"}),
        )
        .call("grant", json!({}))
        .text("Looks fine.")
        .text("Done.");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let own = Agent::new("You review code.").tools([grant()]);
    let reviewer = Subagent::new("reviewer", "Reviews code.").agent(move |_| own.clone());
    let task = Task::new([reviewer]).on_event({
        let seen = seen.clone();
        move |p| {
            if let Event::ActionStarted { name, .. } = &p.event {
                seen.lock().unwrap().push(format!("{}:{name}", p.agent));
            }
        }
    });
    let agent = Agent::new("You lead.").tools([task.tool()]);
    let rt = Runtime::builder().provider(provider.clone()).build();
    let session = rt.session(&agent, SessionId::from("top"));
    let mut turn = session.prompt("Go").await.unwrap();
    let mut logs = Vec::new();
    while let Some(event) = turn.next_event().await {
        if let Event::ActionLog { text, .. } = event {
            logs.push(text);
        }
    }
    assert_eq!(provider.requests()[1].system, "You review code.");
    assert_eq!(*seen.lock().unwrap(), ["reviewer:grant"]);
    assert_eq!(logs, ["grant {}"]);
}

#[tokio::test]
async fn bad_calls_are_errors_the_model_can_fix() {
    let provider = ScriptedProvider::new()
        .calls(&[
            (TASK_TOOL, json!({"agent": "nobody", "prompt": "x"})),
            (TASK_TOOL, json!({"agent": "explore"})),
        ])
        .text("Done.");
    let agent = Agent::new("x").tools([Task::new([explore()]).tool()]);
    let rt = Runtime::builder().provider(provider).build();
    let session = rt.session(&agent, SessionId::from("top"));
    session.prompt("Go").await.unwrap().wait().await.unwrap();
    let history = session.history().await.unwrap();
    let text = results(&history);
    assert!(
        text.contains("unknown subagent `nobody`; the subagents are: explore"),
        "{text}"
    );
    assert!(text.contains("missing `prompt`"), "{text}");
    assert!(child_ids(&rt).await.is_empty());
}

#[tokio::test]
async fn long_reports_are_cut() {
    let provider = ScriptedProvider::new()
        .call(TASK_TOOL, json!({"agent": "explore", "prompt": "x"}))
        .text(&"é".repeat(100))
        .text("Done.");
    let agent = Agent::new("x").tools([Task::new([explore()]).max_result_bytes(51).tool()]);
    let rt = Runtime::builder().provider(provider).build();
    let session = rt.session(&agent, SessionId::from("top"));
    session.prompt("Go").await.unwrap().wait().await.unwrap();
    let history = session.history().await.unwrap();
    let text = results(&history);
    assert!(
        text.starts_with(&"é".repeat(25)) && text.contains("150 more bytes"),
        "{text}"
    );
}

#[test]
fn definitions_parse_and_become_subagents() {
    let def = Definition::parse("---\nname: explore\ndescription: Reads code.\nmax_steps: 12\n---\nReport with path:line.\n").unwrap();
    assert_eq!(def.max_steps, Some(12));
    let sub = Subagent::from_definition(def);
    assert_eq!((sub.name(), sub.description()), ("explore", "Reads code."));
    assert!(
        Definition::parse("---\nname: Explore\ndescription: x\n---\n")
            .unwrap_err()
            .contains("lowercase")
    );
    assert!(
        Definition::parse("---\nname: explore\n---\n")
            .unwrap_err()
            .contains("description")
    );
    assert!(Definition::parse("no frontmatter").is_err());
}

#[tokio::test]
async fn aborting_the_parent_aborts_the_child() {
    let provider = ScriptedProvider::new()
        .call(TASK_TOOL, json!({"agent": "explore", "prompt": "Wait"}))
        .call("wait", json!({}))
        .fallback(|_| manifatura_testing::reply(vec![Content::text("late")], StopReason::Stop));
    let wait = Tool::new("wait", "Waits until aborted.").run_json(
        json!({"type": "object"}),
        |_input: Value, cx: ToolCx| async move {
            cx.abort().aborted().await;
            Ok::<_, ToolError>("stopped".to_string())
        },
    );
    let agent = Agent::new("x").tools([wait, Task::new([explore()]).tool()]);
    let rt = Runtime::builder().provider(provider.clone()).build();
    let session = rt.session(&agent, SessionId::from("top"));
    let mut turn = session.prompt("Go").await.unwrap();
    while let Some(event) = turn.next_event().await {
        if matches!(&event, Event::ActionLog { text, .. } if text.starts_with("wait")) {
            turn.abort();
        }
    }
    assert!(matches!(turn.wait().await, Err(Error::Aborted)));
    // Neither the parent nor the child asked the model again.
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn an_app_can_run_a_subagent_itself() {
    let provider = ScriptedProvider::new()
        .call("grant", json!({}))
        .text("main is in src/main.rs:1");
    let task = Task::new([explore()]);
    let agent = Agent::new("You are a coding agent.").tools([grant(), task.tool()]);
    let rt = Runtime::builder().provider(provider.clone()).build();
    let session = rt.session(&agent, SessionId::from("top"));
    session.set_state("approval.read", true).await.unwrap();

    let lines = Arc::new(Mutex::new(Vec::new()));
    let log = {
        let lines = lines.clone();
        move |line| lines.lock().unwrap().push(line)
    };
    let result = task
        .run(&session, "explore", "Where is main?", &Abort::new(), log)
        .await;
    assert_eq!(result.output, "main is in src/main.rs:1");
    assert!(!result.is_error);
    assert_eq!(*lines.lock().unwrap(), ["grant {}"]);

    // The child is the session's own agent, with the brief before the task.
    let child_req = &provider.requests()[0];
    assert_eq!(child_req.system, "You are a coding agent.");
    assert_eq!(
        child_req.messages[0].text(),
        "You explore for another agent.\n\nWhere is main?"
    );
    // Its approvals came back, and the parent's conversation is untouched.
    assert_eq!(
        session.state::<bool>("approval.grep").await.unwrap(),
        Some(true)
    );
    assert!(session.history().await.unwrap().is_empty());
    let child = rt.session(&agent, child_ids(&rt).await.remove(0));
    assert_eq!(
        child.state::<bool>("approval.read").await.unwrap(),
        Some(true)
    );
    let lineage = child.lineage().await.unwrap().unwrap();
    assert_eq!((lineage.origin, lineage.depth), (Origin::App, 1));

    let unknown = task
        .run(&session, "nobody", "x", &Abort::new(), |_| {})
        .await;
    assert!(unknown.is_error && unknown.output.contains("unknown subagent"));
}

/// The text of the system notes at the end of a request's messages.
fn notes(req: &ModelRequest) -> Vec<String> {
    req.messages
        .iter()
        .rev()
        .take_while(|m| m.role == Role::System)
        .map(|m| m.text())
        .collect()
}

#[tokio::test]
async fn a_child_counts_its_steps_and_writes_its_report_on_the_last() {
    let provider = ScriptedProvider::new()
        .call(
            TASK_TOOL,
            json!({"agent": "explore", "prompt": "Look around"}),
        )
        .call("grant", json!({}))
        .call("grant", json!({}))
        .call("grant", json!({}))
        .text("Here is what I found.")
        .text("Done.");
    let sub = explore_within(4);
    let agent = Agent::new("x").tools([grant(), Task::new([sub]).tool()]);
    let rt = Runtime::builder().provider(provider.clone()).build();
    let session = rt.session(&agent, SessionId::from("top"));
    session.prompt("Go").await.unwrap().wait().await.unwrap();

    let child: Vec<ModelRequest> = provider.requests()[1..5].to_vec();
    assert!(notes(&child[0]).is_empty() && notes(&child[1]).is_empty());
    assert!(
        notes(&child[2]).iter().any(|n| n.contains("Step 3 of 4")),
        "{:?}",
        notes(&child[2])
    );
    let last = notes(&child[3]);
    assert!(last.iter().any(|n| n.contains("last step")), "{last:?}");
    // Tools stay declared on the last step; only calling them is off.
    assert_eq!(child[3].tool_choice, ToolChoice::Off);
    assert_eq!(child[3].tools, child[0].tools);
    assert!(child[..3].iter().all(|r| r.tool_choice == ToolChoice::Auto));
    // Each request only adds to the one before: a note taken out again would change what the
    // model's reasoning was about, and Claude refuses that.
    for pair in child.windows(2) {
        assert!(pair[1].messages.starts_with(&pair[0].messages));
    }
    // The parent never sees the notes.
    assert!(
        provider.requests()[5]
            .messages
            .iter()
            .all(|m| !m.text().contains("last step"))
    );
    let history = session.history().await.unwrap();
    assert_eq!(results(&history), "Here is what I found.");
}

#[tokio::test]
async fn a_child_runs_on_its_parents_model_or_its_own() {
    let mut provider =
        ScriptedProvider::new().call(TASK_TOOL, json!({"agent": "explore", "prompt": "Look"}));
    for _ in 0..3 {
        provider = provider.call("grant", json!({}));
    }
    let provider = provider.text("Found it.").text("Done.");
    let agent = Agent::new("x")
        .model("base")
        .tools([grant(), Task::new([explore_within(3)]).tool()]);
    let rt = Runtime::builder().provider(provider.clone()).build();
    let session = rt.session(&agent, SessionId::from("top"));
    // The parent session switched model and effort; its child follows.
    session.set_model("chosen").await.unwrap();
    session
        .set_reasoning(EffortChoice::Set(Effort::High))
        .await
        .unwrap();
    session.prompt("Go").await.unwrap().wait().await.unwrap();
    let child = &provider.requests()[1..4];
    assert!(
        child
            .iter()
            .all(|r| r.model == "chosen" && r.reasoning == Some(Effort::High))
    );
    // Its budget's last step is for the report.
    assert_eq!(child[2].tool_choice, ToolChoice::Off);

    // One that names a model and an effort runs on them.
    let provider = ScriptedProvider::new()
        .call(TASK_TOOL, json!({"agent": "explore", "prompt": "Look"}))
        .text("Found it.")
        .text("Done.");
    let sub = Subagent::new("explore", "Reads code.")
        .agent(|parent| parent.model("small").reasoning(Effort::Low));
    let agent = Agent::new("x").model("base").tools([Task::new([sub])
        .on_event(|progress| {
            assert_eq!(progress.status.model.as_deref(), Some("small"));
            assert_eq!(progress.status.reasoning, Some(Effort::Low));
        })
        .tool()]);
    let rt = Runtime::builder().provider(provider.clone()).build();
    let session = rt.session(&agent, SessionId::from("top"));
    session.prompt("Go").await.unwrap().wait().await.unwrap();
    let child = &provider.requests()[1];
    assert_eq!(
        (child.model.as_str(), child.reasoning),
        ("small", Some(Effort::Low))
    );
}

#[test]
fn a_definition_may_name_a_model_and_an_effort() {
    let def = Definition::parse("---\nname: a\ndescription: x\nmodel: small\neffort: low\n---\n")
        .unwrap();
    assert_eq!(
        (def.model.as_deref(), def.effort),
        (Some("small"), Some(Effort::Low))
    );
    assert!(Definition::parse("---\nname: a\ndescription: x\neffort: lots\n---\n").is_err());
}

#[test]
fn a_definition_passes_its_rules_through_and_refuses_other_keys() {
    let def = Definition::parse(
        "---\nname: a\ndescription: x\nrules:\n  deny: [\"mcp__github__*\"]\n  ask: [\"exec_command(git push)\"]\n---\n",
    )
    .unwrap();
    assert_eq!(
        def.rules.unwrap(),
        json!({"deny": ["mcp__github__*"], "ask": ["exec_command(git push)"]})
    );
    assert_eq!(
        Definition::parse("---\nname: a\ndescription: x\n---\n")
            .unwrap()
            .rules,
        None
    );
    let old = Definition::parse("---\nname: a\ndescription: x\ntools: read, grep\n---\n");
    assert!(
        old.unwrap_err().contains("tools"),
        "a key it does not know is an error"
    );
}

/// A tool that answers `ok`.
fn echo(name: &str) -> Tool {
    Tool::new(name, "Echoes.").run_json(
        json!({"type": "object"}),
        |_i: Value, _cx: ToolCx| async move { Ok::<_, ToolError>("ok".to_string()) },
    )
}

/// Runs one task for `sub` from a parent with `grant`, `look`, an MCP tool `exa__search` and the
/// task tool; the requests the model got.
async fn run_one(sub: Subagent) -> Vec<ModelRequest> {
    let provider = ScriptedProvider::new()
        .call(TASK_TOOL, json!({"agent": sub.name(), "prompt": "Look"}))
        .text("Looked.")
        .text("Done.");
    let agent = Agent::new("You lead.").tools([
        grant(),
        echo("look"),
        echo("exa__search").with_remote_origin("exa", "search"),
        Task::new([sub]).tool(),
    ]);
    let rt = Runtime::builder().provider(provider.clone()).build();
    rt.session(&agent, SessionId::from("top"))
        .prompt("Go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    provider.requests()
}

fn names(req: &ModelRequest) -> Vec<&str> {
    req.tools.iter().map(|t| t.name.as_str()).collect()
}

#[tokio::test]
async fn a_defined_subagent_runs_its_body_as_its_prompt_with_only_its_tools() {
    let def = Definition::parse(
        "---\nname: researcher\ndescription: Researches.\ntools: [look, \"mcp__exa__*\"]\n---\nYou research for another agent.\n",
    )
    .unwrap();
    assert!(!def.fork && def.agents_md);
    let requests = run_one(Subagent::from_definition(def)).await;
    let child = &requests[1];
    assert_eq!(child.system, "You research for another agent.\n");
    assert_eq!(
        names(child),
        ["look", "exa__search"],
        "the others are never offered"
    );
    assert_eq!(child.messages.len(), 1);
    assert_eq!(
        child.messages[0].text(),
        "Look",
        "no brief: the body is the prompt"
    );

    let all = Definition::parse("---\nname: all\ndescription: x\n---\nBody.\n").unwrap();
    let requests = run_one(Subagent::from_definition(all)).await;
    assert_eq!(requests[1].system, "Body.\n");
    assert_eq!(
        names(&requests[1]),
        names(&requests[0]),
        "without `tools`, all of them"
    );

    // `max_steps` adds a budget: with one step, the child's only request is its report.
    let one =
        Definition::parse("---\nname: one\ndescription: x\nmax_steps: 1\n---\nBody.\n").unwrap();
    let requests = run_one(Subagent::from_definition(one)).await;
    assert_eq!(requests[1].tool_choice, ToolChoice::Off);
    assert_eq!(requests[0].tool_choice, ToolChoice::Auto);
}

#[tokio::test]
async fn a_fork_runs_its_parents_prompt_and_tools_with_the_body_as_its_brief() {
    let def =
        Definition::parse("---\nname: helper\ndescription: Helps.\nfork: true\n---\nYou help.\n")
            .unwrap();
    assert!(def.fork);
    let requests = run_one(Subagent::from_definition(def)).await;
    assert_eq!(requests[1].system, requests[0].system);
    assert_eq!(requests[1].tools, requests[0].tools);
    assert_eq!(requests[1].messages[0].text(), "You help.\n\nLook");
}

#[tokio::test]
async fn a_subagent_is_built_from_the_parents_agent_when_the_task_starts() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let sub = Subagent::new("built", "Built.").agent(move |parent| {
        let tools: Vec<String> = parent
            .tool_list()
            .iter()
            .map(|t| t.name().to_owned())
            .collect();
        s.lock().unwrap().push(tools);
        parent
            .with_instructions("Built for the task.")
            .without_tool("grant")
    });
    let requests = run_one(sub).await;
    assert_eq!(
        seen.lock().unwrap()[0],
        ["grant", "look", "exa__search", "task"]
    );
    assert_eq!(requests[1].system, "Built for the task.");
    assert!(!names(&requests[1]).contains(&"grant"));
}

#[test]
fn a_definition_reads_tools_fork_and_agents_md_and_refuses_what_a_fork_cannot_use() {
    let def = Definition::parse(
        "---\nname: a\ndescription: x\ntools: [read, \"mcp__gh__*\"]\nagents_md: false\n---\n",
    )
    .unwrap();
    assert_eq!(def.tools.unwrap(), ["read", "mcp__gh__*"]);
    assert!(!def.agents_md);
    for extra in ["tools: [read]", "agents_md: false"] {
        let text = format!("---\nname: a\ndescription: x\nfork: true\n{extra}\n---\n");
        assert!(
            Definition::parse(&text).unwrap_err().contains("fork"),
            "{extra}"
        );
    }
}

#[test]
fn patterns_name_tools_by_their_name_or_as_mcp_tools() {
    let search = echo("exa__search").with_remote_origin("exa", "search");
    let look = echo("look");
    for (pattern, on_search, on_look) in [
        ("look", false, true),
        ("exa__search", true, false),
        ("mcp__exa__search", true, false),
        ("mcp__exa__*", true, false),
        ("mcp__*", true, false),
        ("*", true, true),
        ("lo*k", false, true),
        ("mcp__gh__*", false, false),
    ] {
        assert_eq!(
            manifatura_actions::tool_matches(pattern, &search),
            on_search,
            "{pattern}"
        );
        assert_eq!(
            manifatura_actions::tool_matches(pattern, &look),
            on_look,
            "{pattern}"
        );
    }
    let agent = Agent::new("x").tools([look, search, echo("other")]);
    let kept = keep_tools(
        agent.clone(),
        Some(&["mcp__exa__*".to_string(), "look".into()]),
    );
    let kept: Vec<&str> = kept.tool_list().iter().map(|t| t.name()).collect();
    assert_eq!(kept, ["look", "exa__search"]);
    assert_eq!(keep_tools(agent, None).tool_list().len(), 3);
}

// A child that fails: the parent's `task` call reports it, and the parent goes on.

/// Runs a parent whose first step starts `explore`, whose child's steps `child` scripts, and
/// whose next step answers "carried on". Gives the parent's task result and its reply.
async fn parent_after_child(
    child: impl FnOnce(ScriptedProvider) -> ScriptedProvider,
    store: Arc<dyn Store>,
) -> (bool, String, String) {
    let provider =
        ScriptedProvider::new().call(TASK_TOOL, json!({"agent": "explore", "prompt": "Look"}));
    let provider = child(provider).text("carried on");
    let agent = Agent::new("x").tools([Task::new([explore()]).tool()]);
    let rt = Runtime::builder().provider(provider).store(store).build();
    let session = rt.session(&agent, SessionId::from("top"));
    let reply = session
        .prompt("Go")
        .await
        .unwrap()
        .wait()
        .await
        .expect("the parent goes on");
    let history = session.history().await.unwrap();
    let (is_error, output) = history
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::ToolResult {
                is_error, output, ..
            } => Some((*is_error, output.clone())),
            _ => None,
        })
        .unwrap();
    (is_error, output, reply.into_reply().unwrap().text)
}

#[tokio::test]
async fn a_child_whose_model_fails_gives_the_parent_an_error_with_the_reason() {
    let (is_error, output, reply) = parent_after_child(
        |p| p.with(|_| Response::error(ErrorKind::Server, "the model is down")),
        Arc::new(MemoryStore::new()),
    )
    .await;
    assert!(is_error && output.contains("the model is down"), "{output}");
    assert_eq!(reply, "carried on");
}

#[tokio::test]
async fn a_child_that_panics_gives_the_parent_an_error() {
    let (is_error, output, reply) = parent_after_child(
        |p| p.with(|_| panic!("child broke")),
        Arc::new(MemoryStore::new()),
    )
    .await;
    assert!(is_error && output.contains("child broke"), "{output}");
    assert_eq!(reply, "carried on");
}

#[tokio::test]
async fn a_child_whose_store_fails_gives_the_parent_an_error_and_leaves_its_session_alone() {
    let store = Arc::new(manifatura_testing::FailingStore::new(MemoryStore::new()));
    store.break_where(|id| id.as_str().contains(".explore-"));
    // The child fails as it starts, before asking the model anything.
    let (is_error, output, reply) = parent_after_child(|p| p, store.clone()).await;
    assert!(is_error && output.contains("explore"), "{output}");
    assert_eq!(reply, "carried on");
    // The parent's session is whole: its reply is stored after the failed task.
    let kept = store.load(&SessionId::from("top")).await.unwrap();
    assert!(kept.iter().any(
        |e| matches!(&e.record, Record::Message { message } if message.text() == "carried on")
    ));
}

#[tokio::test]
async fn a_child_aborted_by_its_parent_leaves_its_session_readable_with_its_calls_answered() {
    let provider = ScriptedProvider::new()
        .call(TASK_TOOL, json!({"agent": "explore", "prompt": "Wait"}))
        .call("wait", json!({}));
    let wait = Tool::new("wait", "Waits until aborted.").run_json(
        json!({"type": "object"}),
        |_input: Value, cx: ToolCx| async move {
            cx.abort().aborted().await;
            Ok::<_, ToolError>("stopped".to_string())
        },
    );
    let agent = Agent::new("x").tools([wait, Task::new([explore()]).tool()]);
    let rt = Runtime::builder().provider(provider).build();
    let session = rt.session(&agent, SessionId::from("top"));
    let mut turn = session.prompt("Go").await.unwrap();
    while let Some(event) = turn.next_event().await {
        if matches!(&event, Event::ActionLog { text, .. } if text.starts_with("wait")) {
            turn.abort();
        }
    }
    assert!(matches!(turn.wait().await, Err(Error::Aborted)));

    let children = child_ids(&rt).await;
    assert_eq!(children.len(), 1);
    let entries = rt.store().load(&children[0]).await.unwrap();
    let history = Entry::history(&entries);
    // The call the child was making has its result: it saw the abort and stopped.
    assert_eq!(history.last().unwrap().role, Role::Tool);
    assert_eq!(results(&history), "stopped");
    // And the parent's call to the child is answered too.
    let parent = session.history().await.unwrap();
    assert!(results(&parent).contains("aborted"), "{}", results(&parent));
}

/// What a store held at this moment: what a process that died here leaves behind.
async fn snapshot(store: &dyn Store) -> Arc<MemoryStore> {
    let copy = Arc::new(MemoryStore::new());
    for meta in store.list().await.unwrap() {
        let entries = store.load(&meta.id).await.unwrap();
        copy.append(&meta.id, &entries).await.unwrap();
    }
    copy
}

#[tokio::test]
async fn a_parent_and_child_cut_off_mid_turn_both_reopen_and_answer_their_calls() {
    let provider = ScriptedProvider::new()
        .call(TASK_TOOL, json!({"agent": "explore", "prompt": "Wait"}))
        .call("wait", json!({}));
    let wait = Tool::new("wait", "Waits until aborted.").run_json(
        json!({"type": "object"}),
        |_input: Value, cx: ToolCx| async move {
            cx.abort().aborted().await;
            Ok::<_, ToolError>("stopped".to_string())
        },
    );
    let agent = Agent::new("x").tools([wait, Task::new([explore()]).tool()]);
    let rt = Runtime::builder().provider(provider).build();
    let session = rt.session(&agent, SessionId::from("top"));
    let mut turn = session.prompt("Go").await.unwrap();
    // The process dies while the child waits: what the store holds then is all there is.
    let mut left = None;
    while let Some(event) = turn.next_event().await {
        if matches!(&event, Event::ActionLog { text, .. } if text.starts_with("wait")) {
            left = Some(snapshot(&**rt.store()).await);
            turn.abort();
        }
    }
    let left = left.unwrap();

    let provider = ScriptedProvider::new()
        .text("the parent goes on")
        .text("the child goes on");
    let rt = Runtime::builder()
        .provider(provider.clone())
        .store(left.clone())
        .build();
    let child_id = child_ids(&rt).await.remove(0);
    // Both load, each ending in the call it was making.
    let parent = rt.session(&agent, SessionId::from("top"));
    let child = rt.session(&agent, child_id.clone());
    for s in [&parent, &child] {
        let last = s.history().await.unwrap().last().unwrap().clone();
        assert_eq!(last.role, Role::Assistant);
        assert_eq!(last.tool_calls().len(), 1);
    }
    // Each one's next turn answers its call as interrupted before its prompt.
    parent.prompt("Go on").await.unwrap().wait().await.unwrap();
    child.prompt("Go on").await.unwrap().wait().await.unwrap();
    for req in provider.requests() {
        let n = req.messages.len();
        assert_eq!(req.messages[n - 1].text(), "Go on");
        assert!(matches!(
            &req.messages[n - 2].content[0],
            Content::ToolResult { is_error: true, .. }
        ));
    }
}
