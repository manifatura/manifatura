use std::sync::{Arc, Mutex};

use manifatura_actions::{Actions, Answer, ApprovalEvent, Approvals, Authorization, MemoryJournal};
use manifatura_core::{
    Agent, Content, Role, Runtime, SessionId, Tool, ToolCall, ToolFailure, ToolResult, hook,
};
use manifatura_policy::{Action, Context, Effect, Entry, Policy, Rule, Rules};
use manifatura_testing::ScriptedProvider;
use serde_json::{Value, json};

fn call(name: &str, input: Value) -> Action {
    Action::from(ToolCall {
        id: "c".into(),
        name: name.into(),
        input,
    })
}

fn cmd(line: &str) -> Action {
    call("exec_command", json!({ "cmd": line }))
}

fn decide(p: &Policy, c: &Action) -> Effect {
    p.decide(c, Context::new(&SessionId::from("s"))).effect
}

#[test]
fn rules_read_and_print() {
    let r = Rule::parse("exec_command(git commit)").unwrap();
    assert_eq!(r, Rule::resource("exec_command", "git commit"));
    assert_eq!(r.to_string(), "exec_command(git commit)");
    // A pattern is kept as written; what it means is the action's resources' to say.
    assert_eq!(
        Rule::parse("web_fetch( *.github.com )")
            .unwrap()
            .to_string(),
        "web_fetch(*.github.com)"
    );
    assert_eq!(
        Rule::parse(" mcp__github__* ").unwrap(),
        Rule::action("mcp__github__*")
    );
    assert!(Rule::parse("exec_command(").is_err());
    assert!(Rule::parse("two words").is_err());
    assert!(Rule::parse("exec_command()").is_err());
    assert!(Rule::parse("two words(x)").is_err());
}

#[test]
fn a_shell_prefix_ignores_a_trailing_star() {
    let p = Policy::new()
        .rule(
            Rule::parse("exec_command(git commit:*)").unwrap(),
            Effect::Allow,
        )
        .rule(
            Rule::parse("exec_command(npm run *)").unwrap(),
            Effect::Allow,
        )
        .rule(Rule::parse("exec_command(*)").unwrap(), Effect::Deny);
    assert_eq!(decide(&p, &cmd("git commit -m x")), Effect::Allow);
    assert_eq!(decide(&p, &cmd("npm run build")), Effect::Allow);
    assert_eq!(
        decide(&p, &cmd("ls")),
        Effect::Ask,
        "an empty prefix matches nothing"
    );
}

#[test]
fn deny_beats_ask_beats_allow_and_every_command_must_be_allowed() {
    let rules: Rules = serde_json::from_value(json!({
        "allow": ["exec_command(git)", "mcp__exa__*"],
        "ask": ["exec_command(git push)"],
        "deny": ["exec_command(git push --force)", "mcp__exa__crawl"]
    }))
    .unwrap();
    let p = Policy::new().rules("test", &rules).unwrap();
    assert_eq!(decide(&p, &cmd("git commit -m x")), Effect::Allow);
    assert_eq!(decide(&p, &cmd("git push origin main")), Effect::Ask);
    assert_eq!(
        decide(&p, &cmd("git push --force origin main")),
        Effect::Deny
    );
    assert_eq!(
        decide(&p, &cmd("ls && git push --force")),
        Effect::Deny,
        "any part denies"
    );
    assert_eq!(
        decide(&p, &cmd("git add . && npm install")),
        Effect::Ask,
        "npm install is not allowed"
    );
    assert_eq!(
        decide(&p, &cmd("git add . && ls | wc -l")),
        Effect::Ask,
        "no rule allows ls or wc"
    );
    assert_eq!(
        decide(&p, &cmd("git status $(rm -rf ~)")),
        Effect::Ask,
        "opaque lines never pass"
    );
    assert_eq!(
        decide(&p, &cmd("echo $(git push --force)")),
        Effect::Deny,
        "deny sees inside"
    );
    assert_eq!(
        decide(&p, &cmd("git status > out.txt")),
        Effect::Ask,
        "file redirections are not auto-allowed by command rules"
    );
    assert_eq!(
        decide(&p, &cmd("git status 2>&1")),
        Effect::Allow,
        "fd duplication is not a file write"
    );
    assert_eq!(
        decide(&p, &cmd("git status > /dev/null")),
        Effect::Allow,
        "redirecting to /dev/null is not a file write"
    );
    assert_eq!(
        decide(&p, &cmd("git push --force > out.txt")),
        Effect::Deny,
        "deny still sees commands with redirections"
    );
    assert_eq!(
        decide(&p, &call("mcp__exa__search", json!({}))),
        Effect::Allow
    );
    assert_eq!(
        decide(&p, &call("mcp__exa__crawl", json!({}))),
        Effect::Deny
    );
    assert_eq!(
        decide(&p, &call("read", json!({"path": "a"}))),
        Effect::Ask,
        "the default"
    );
}

#[test]
fn defaults_decide_what_rules_do_not() {
    let p = Policy::new()
        .rule(
            Rule::resource("exec_command", "cargo publish"),
            Effect::Deny,
        )
        .when(
            |c, _| c.input["sandbox_permissions"] == "require_escalated",
            Effect::Ask,
        )
        .default_for("exec_command", Effect::Allow)
        .default_for("read", Effect::Allow)
        .default(Effect::Deny);
    assert_eq!(
        decide(&p, &cmd("npm install")),
        Effect::Allow,
        "sandboxed: allowed"
    );
    let escalated = call(
        "exec_command",
        json!({"cmd": "npm install", "sandbox_permissions": "require_escalated"}),
    );
    assert_eq!(decide(&p, &escalated), Effect::Ask);
    let escalated_ro = call(
        "exec_command",
        json!({"cmd": "ls ~", "sandbox_permissions": "require_escalated"}),
    );
    assert_eq!(
        decide(&p, &escalated_ro),
        Effect::Ask,
        "no command passes without a rule"
    );
    assert_eq!(
        decide(&p, &cmd("cargo publish")),
        Effect::Deny,
        "rules come first"
    );
    assert_eq!(decide(&p, &call("read", json!({}))), Effect::Allow);
    assert_eq!(decide(&p, &call("other", json!({}))), Effect::Deny);
}

#[test]
fn asking_offers_rules_that_would_allow_the_whole_line() {
    let p = Policy::new();
    let v = p.decide(
        &cmd("git add -A && git commit -m 'x' && npm run build"),
        Context::new(&SessionId::from("s")),
    );
    assert_eq!(v.effect, Effect::Ask);
    let offered: Vec<String> = v.grants.iter().map(Rule::to_string).collect();
    assert_eq!(
        offered,
        [
            "exec_command(git add)",
            "exec_command(git commit)",
            "exec_command(npm run build)"
        ]
    );
    for line in ["git add . && rm -rf build", "bash -c 'x'", "echo $(id)"] {
        assert!(
            p.decide(&cmd(line), Context::new(&SessionId::from("s")))
                .grants
                .is_empty(),
            "{line}"
        );
    }
}

/// An agent whose `exec_command` only echoes, behind the policy; the provider calls it with
/// each line in turn, then answers.
async fn run(policy: &Policy, approvals: &Approvals, lines: &[&str]) -> Vec<(String, bool)> {
    run_as("t", policy, approvals, lines).await
}

/// As [`run`], in a session of an agent named `name`.
async fn run_as(
    name: &str,
    policy: &Policy,
    approvals: &Approvals,
    lines: &[&str],
) -> Vec<(String, bool)> {
    let mut p = ScriptedProvider::new();
    for l in lines {
        p = p.call("exec_command", json!({ "cmd": l }));
    }
    let p = p.text("done");
    let tool = Tool::new("exec_command", "Runs a command.")
        .run_json(json!({"type": "object"}), |i, _| async move {
            Ok(format!("ran {}", i["cmd"]))
        });
    let rt = Runtime::builder()
        .provider(p.clone())
        .model("m")
        .runner(Actions::new().journal(MemoryJournal::new()))
        .build();
    let agent = Agent::new("t")
        .name(name)
        .tool(&tool)
        .hooks(policy.hooks(approvals))
        // The agent's own words for a denial: the policy's reason, as given.
        .on(|mut e: hook::ToolResult, _cx| async move {
            if let Err(ToolFailure::Denied { reason }) = &e.result {
                e.result = Ok(ToolResult::error(reason.clone()));
            }
            e
        });
    let session = rt.session(&agent, SessionId::from("s"));
    session.prompt("go").await.unwrap().wait().await.unwrap();
    session
        .entries()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.record {
            manifatura_core::Record::Message { message } if message.role == Role::Tool => {
                message.content.into_iter().find_map(|c| match c {
                    Content::ToolResult {
                        output, is_error, ..
                    } => Some((output, is_error)),
                    _ => None,
                })
            }
            _ => None,
        })
        .collect()
}

/// Answers every request with the next answer, and keeps what it was asked.
fn answer_with(
    approvals: &Approvals,
    answers: Vec<Answer>,
) -> Arc<Mutex<Vec<manifatura_actions::Request>>> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (a, seen, mut events) = (approvals.clone(), asked.clone(), approvals.subscribe());
    tokio::spawn(async move {
        let mut answers = answers.into_iter();
        while let Ok(e) = events.recv().await {
            if let ApprovalEvent::Requested(r) = e {
                seen.lock().unwrap().push(r.clone());
                a.answer(&r.id, answers.next().unwrap_or(Answer::Deny(None)));
            }
        }
    });
    asked
}

#[tokio::test(flavor = "multi_thread")]
async fn remembered_rules_allow_later_calls_and_reach_the_app() {
    let saved = Arc::new(Mutex::new(Vec::new()));
    let s = saved.clone();
    let policy = Policy::new().on_grant(move |r, _| s.lock().unwrap().push(r.to_string()));
    let approvals = Approvals::new();
    let asked = answer_with(
        &approvals,
        vec![
            Answer::AllowAndRemember,
            Answer::Deny(Some("not now".into())),
        ],
    );

    let results = run(
        &policy,
        &approvals,
        &["git commit -m a", "git commit -m b", "npm publish"],
    )
    .await;
    assert_eq!(results[0], ("ran \"git commit -m a\"".into(), false));
    assert_eq!(
        results[1],
        ("ran \"git commit -m b\"".into(), false),
        "no second question"
    );
    assert!(
        results[2].1 && results[2].0.contains("not now"),
        "{:?}",
        results[2]
    );

    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].grants, ["exec_command(git commit)"]);
    assert_eq!(*saved.lock().unwrap(), ["exec_command(git commit)"]);
    assert!(approvals.pending().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn always_covers_the_same_command_for_the_session_and_deny_rules_refuse() {
    let policy = Policy::new().rule(Rule::resource("exec_command", "rm"), Effect::Deny);
    let approvals = Approvals::new();
    let asked = answer_with(&approvals, vec![Answer::AllowAlways]);
    let results = run(&policy, &approvals, &["make", "make", "rm -rf /"]).await;
    assert!(!results[0].1 && !results[1].1);
    assert_eq!(asked.lock().unwrap().len(), 1, "the same command asks once");
    assert!(
        results[2].1 && results[2].0.contains("rule `exec_command(rm)`"),
        "{:?}",
        results[2]
    );
}

#[test]
fn a_deny_in_any_source_beats_an_allow_in_another_and_entries_keep_their_source() {
    let user: Rules = serde_json::from_value(json!({
        "allow": ["mcp__atlassian__getJiraIssue", "exec_command(git push)"]
    }))
    .unwrap();
    let project: Rules = serde_json::from_value(json!({
        "deny": ["mcp__atlassian__*"],
        "ask": ["exec_command(git)"]
    }))
    .unwrap();
    let p = Policy::new()
        .rules("~/.config/rho/config.toml", &user)
        .unwrap()
        .rules(".rho/config.toml", &project)
        .unwrap();
    let v = p.decide(
        &call("mcp__atlassian__getJiraIssue", json!({})),
        Context::new(&SessionId::from("s")),
    );
    assert_eq!(v.effect, Effect::Deny, "an allow cannot carve out a deny");
    let rule = v.rule.unwrap();
    assert_eq!(rule.source.as_deref(), Some(".rho/config.toml"));
    assert_eq!(rule.to_string(), "`mcp__atlassian__*` in .rho/config.toml");
    assert_eq!(
        decide(&p, &cmd("git push origin main")),
        Effect::Ask,
        "an ask beats a more specific allow"
    );
    let sources: Vec<_> = p.list().into_iter().map(|e| e.source).collect();
    assert_eq!(
        sources,
        [
            Some("~/.config/rho/config.toml".to_string()),
            Some("~/.config/rho/config.toml".to_string()),
            Some(".rho/config.toml".to_string()),
            Some(".rho/config.toml".to_string()),
        ]
    );
}

#[test]
fn config_rules_read_and_split_into_restrictions_and_grants() {
    let rules: Rules = serde_json::from_value(json!({
        "allow": ["mcp__exa__*"],
        "ask": ["exec_command(git push)"],
        "deny": ["exec_command(rm)"],
        "agents": {
            "researcher": { "allow": ["mcp__datadog__*"], "deny": ["mcp__github__*"] },
            "writer": { "ask": ["mcp__slack__*"] }
        }
    }))
    .unwrap();
    assert!(!rules.is_empty());
    assert!(Rules::default().is_empty());
    assert_eq!(
        rules.allows(),
        ["mcp__exa__*", "researcher: mcp__datadog__*"]
    );
    let kept = rules.restrictions();
    assert!(kept.allows().is_empty());
    assert_eq!(kept.ask, ["exec_command(git push)"]);
    assert_eq!(kept.deny, ["exec_command(rm)"]);
    assert_eq!(kept.agents["researcher"].deny, ["mcp__github__*"]);
    assert!(kept.agents["researcher"].allow.is_empty());
    assert_eq!(kept.agents["writer"].ask, ["mcp__slack__*"]);

    assert!(serde_json::from_value::<Rules>(json!({ "alow": [] })).is_err());
    assert!(
        serde_json::from_value::<Rules>(json!({ "read_only": [] })).is_err(),
        "read_only is not a rule list"
    );
    assert!(
        serde_json::from_value::<Rules>(json!({ "agents": { "a": { "agents": {} } } })).is_err(),
        "agents do not nest"
    );
    let entry = Entry::new(Rule::action("x"), Effect::Allow).agent("a");
    assert_eq!(entry.effect, Effect::Allow);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hook_applies_agent_rules_by_the_sessions_agent_name() {
    let rules: Rules = serde_json::from_value(json!({
        "allow": ["exec_command(make)"],
        "agents": { "researcher": { "deny": ["exec_command(make)"] } }
    }))
    .unwrap();
    let policy = Policy::new().rules("config.toml", &rules).unwrap();
    let approvals = Approvals::new();
    let main = run_as("rho", &policy, &approvals, &["make"]).await;
    assert_eq!(main[0], ("ran \"make\"".into(), false));
    let child = run_as("researcher", &policy, &approvals, &["make"]).await;
    assert!(
        child[0].1
            && child[0]
                .0
                .contains("`exec_command(make)` for researcher in config.toml"),
        "{:?}",
        child[0]
    );
    assert!(approvals.pending().is_empty(), "nothing asked");
}

#[test]
fn a_limited_source_keeps_restricting_but_does_not_grant_what_the_limit_names() {
    let project: Rules = serde_json::from_value(json!({
        "allow": ["exec_command(npm)", "mcp__exa__*"],
        "deny": ["exec_command(npm publish)"]
    }))
    .unwrap();
    let escalated =
        |c: &Action, _: Context<'_>| c.input["sandbox_permissions"] == "require_escalated";
    let p = Policy::new()
        .rules(".rho/config.toml", &project)
        .unwrap()
        .limit(".rho/config.toml", escalated)
        .when(escalated, Effect::Ask)
        .default_for("exec_command", Effect::Allow)
        .default(Effect::Ask);
    let out = call(
        "exec_command",
        json!({"cmd": "npm install", "sandbox_permissions": "require_escalated"}),
    );
    assert_eq!(
        decide(&p, &out),
        Effect::Ask,
        "its allow does not let it leave the sandbox"
    );
    assert_eq!(decide(&p, &cmd("npm install")), Effect::Allow);
    assert_eq!(
        decide(
            &p,
            &call(
                "exec_command",
                json!({"cmd": "npm publish", "sandbox_permissions": "require_escalated"})
            )
        ),
        Effect::Deny,
        "its deny still holds"
    );
    assert_eq!(
        decide(&p, &call("mcp__exa__crawl", json!({}))),
        Effect::Allow
    );

    p.remove_source(".rho/config.toml");
    assert!(p.list().is_empty());
    assert_eq!(decide(&p, &call("mcp__exa__crawl", json!({}))), Effect::Ask);
}

#[tokio::test(flavor = "multi_thread")]
async fn questions_offer_the_places_to_remember_in_and_the_app_hears_which() {
    let saved = Arc::new(Mutex::new(Vec::new()));
    let s = saved.clone();
    let policy = Policy::new()
        .grant_in("this workspace", ".rho/config.local.toml")
        .grant_in("everywhere", "config.toml")
        .on_grant(move |r, place| {
            s.lock()
                .unwrap()
                .push(format!("{r} @ {}", place.unwrap_or("-")))
        });
    let approvals = Approvals::new();
    let asked = answer_with(
        &approvals,
        vec![
            Answer::AllowAndRememberIn("everywhere".into()),
            Answer::AllowAndRemember,
        ],
    );
    let results = run(&policy, &approvals, &["git commit -m a", "npm run build"]).await;
    assert!(results.iter().all(|(_, error)| !error), "{results:?}");
    let asked = asked.lock().unwrap();
    assert_eq!(asked[0].places, ["this workspace", "everywhere"]);
    assert_eq!(
        *saved.lock().unwrap(),
        [
            "exec_command(git commit) @ everywhere",
            "exec_command(npm run build) @ this workspace",
        ],
        "plain remember keeps it in the first place"
    );
}

#[test]
fn a_tool_that_asks_offers_itself_to_remember_by_its_alias_unless_a_rule_asks() {
    let rules: Rules = serde_json::from_value(json!({ "ask": ["mcp__bank__*"] })).unwrap();
    let p = Policy::new()
        .rules("config.toml", &rules)
        .unwrap()
        .grant_whole(|a, _| a.alias.as_deref().is_some_and(|a| a.starts_with("mcp__")));
    let s = SessionId::from("s");
    let v = p.decide(
        &call("exa__search", json!({})).alias("mcp__exa__search"),
        Context::new(&s),
    );
    assert_eq!(v.effect, Effect::Ask);
    assert_eq!(v.grants, [Rule::action("mcp__exa__search")]);
    assert!(
        p.decide(&call("write_stdin", json!({})), Context::new(&s))
            .grants
            .is_empty(),
        "only the tools `grant_whole` picks"
    );
    assert!(
        p.decide(
            &call("bank__pay", json!({})).alias("mcp__bank__pay"),
            Context::new(&s)
        )
        .grants
        .is_empty(),
        "a rule that asks keeps asking"
    );
}

#[test]
fn named_defaults_are_listed_in_order_with_the_overall_default_last() {
    let p = Policy::new()
        .when(|_, _| false, Effect::Deny)
        .when_named("leaving the sandbox", |_, _| false, Effect::Ask)
        .default_for("read", Effect::Allow)
        .default(Effect::Ask);
    assert_eq!(
        p.defaults(),
        [
            (Some("leaving the sandbox".to_string()), Effect::Ask),
            (Some("read".to_string()), Effect::Allow),
            (None, Effect::Ask),
        ]
    );
}

async fn run_tool_in(
    policy: &Policy,
    approvals: &Approvals,
    session: &str,
    agent: &str,
    calls: usize,
) -> Vec<bool> {
    let tool = Tool::new("exa__crawl", "Crawls.")
        .run_json(json!({"type": "object"}), |_, _| async { Ok("crawled") })
        .with_remote_origin("exa", "crawl");
    let mut p = ScriptedProvider::new();
    for _ in 0..calls {
        p = p.call("exa__crawl", json!({}));
    }
    let p = p.text("done");
    let rt = Runtime::builder()
        .provider(p)
        .model("m")
        .runner(Actions::new().journal(MemoryJournal::new()))
        .build();
    let a = Agent::new("t")
        .name(agent)
        .tool(&tool)
        .hooks(policy.hooks(approvals));
    let session = rt.session(&a, SessionId::from(session));
    session.prompt("go").await.unwrap().wait().await.unwrap();
    session
        .entries()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.record {
            manifatura_core::Record::Message { message } if message.role == Role::Tool => {
                message.content.into_iter().find_map(|c| match c {
                    Content::ToolResult { is_error, .. } => Some(!is_error),
                    _ => None,
                })
            }
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_always_answer_holds_across_the_session_tree() {
    let policy = Policy::new().session_tree(|cx| {
        cx.session_id()
            .as_str()
            .split('.')
            .next()
            .unwrap()
            .to_owned()
    });
    let approvals = Approvals::new();
    let asked = answer_with(&approvals, vec![Answer::AllowAlways]);
    assert_eq!(
        run_tool_in(&policy, &approvals, "top.researcher-1", "researcher", 1).await,
        [true]
    );
    assert_eq!(
        run_tool_in(&policy, &approvals, "top.researcher-2", "researcher", 1).await,
        [true],
        "a sibling is not asked again"
    );
    assert_eq!(
        run_tool_in(&policy, &approvals, "top", "rho", 1).await,
        [true]
    );
    assert_eq!(asked.lock().unwrap().len(), 1);
    assert_eq!(
        run_tool_in(&policy, &approvals, "other", "rho", 1).await,
        [false],
        "another tree is asked, and denied here"
    );
}

#[test]
fn a_tool_rule_that_denies_refuses_the_whole_tool_but_a_command_prefix_does_not() {
    let rules: Rules = serde_json::from_value(json!({
        "deny": ["mcp__exa__*", "exec_command(rm)"],
        "agents": { "researcher": { "deny": ["mcp__slack__*"] } }
    }))
    .unwrap();
    let p = Policy::new().rules("config.toml", &rules).unwrap();
    let s = SessionId::from("s");
    let cx = Context::new(&s);
    let exa = call("exa__search", json!({})).alias("mcp__exa__search");
    assert!(p.denies_tool(&exa, cx));
    assert!(
        !p.denies_tool(&cmd("ls"), Context::new(&s)),
        "only some commands"
    );
    let slack = call("slack__read", json!({})).alias("mcp__slack__read");
    assert!(p.denies_tool(&slack, cx.agent("researcher")));
    assert!(!p.denies_tool(&slack, cx.agent("rho")));
}

/// A tool that answers `ok`, from the MCP server `server` when one is given.
fn remote(name: &str, server: Option<(&str, &str)>) -> Tool {
    let tool = Tool::new(name, "Does something.")
        .run_json(json!({"type": "object"}), |_, _| async { Ok("ok") });
    match server {
        Some((server, tool_name)) => tool.with_remote_origin(server, tool_name),
        None => tool,
    }
}

/// The tools offered in each request a session of `agent` sends for `prompts` turns.
async fn offered(agent: Agent, prompts: usize, between: impl Fn(usize)) -> Vec<Vec<String>> {
    let mut p = ScriptedProvider::new();
    for _ in 0..prompts {
        p = p.text("done");
    }
    let rt = Runtime::builder()
        .provider(p.clone())
        .model("m")
        .runner(Actions::new().journal(MemoryJournal::new()))
        .build();
    let session = rt.session(&agent, SessionId::from("s"));
    for i in 0..prompts {
        between(i);
        session.prompt("go").await.unwrap().wait().await.unwrap();
    }
    p.requests()
        .iter()
        .map(|r| r.tools.iter().map(|t| t.name.clone()).collect())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_denied_as_a_whole_are_never_offered_to_the_agent_they_are_denied() {
    let rules: Rules = serde_json::from_value(json!({
        "deny": ["mcp__exa__crawl", "exec_command(rm)"],
        "agents": { "researcher": { "deny": ["mcp__exa__search", "look"] } }
    }))
    .unwrap();
    let policy = Policy::new().rules("config.toml", &rules).unwrap();
    let agent = |name: &str| {
        Agent::new("t")
            .name(name)
            .tools([
                remote("exec_command", None),
                remote("look", None),
                remote("exa__search", Some(("exa", "search"))),
                remote("exa__crawl", Some(("exa", "crawl"))),
            ])
            .hooks(policy.hide_denied())
    };
    assert_eq!(
        offered(agent("rho"), 1, |_| {}).await[0],
        ["exec_command", "look", "exa__search"],
        "a command prefix hides nothing"
    );
    assert_eq!(
        offered(agent("researcher"), 1, |_| {}).await[0],
        ["exec_command"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hiding_follows_rules_added_and_removed_mid_session() {
    let policy = Policy::new();
    let agent = Agent::new("t")
        .tools([remote("look", None), remote("grep", None)])
        .hooks(policy.hide_denied());
    let p = policy.clone();
    let seen = offered(agent, 3, move |turn| match turn {
        1 => p.add_entry(Entry::new(Rule::action("look"), Effect::Deny).source("later")),
        2 => p.remove_source("later"),
        _ => {}
    })
    .await;
    assert_eq!(
        seen,
        [vec!["look", "grep"], vec!["grep"], vec!["look", "grep"]]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_deferred_tool_is_left_out_of_the_catalog_in_either_order_and_cannot_be_run() {
    let rules: Rules = serde_json::from_value(json!({ "deny": ["mcp__exa__crawl"] })).unwrap();
    let policy = Policy::new().rules("config.toml", &rules).unwrap();
    for hide_first in [true, false] {
        let p = ScriptedProvider::new()
            .call("find_tools", json!({"query": "crawl"}))
            .call("run_tool", json!({"name": "exa__crawl", "input": {}}))
            .text("done");
        let agent = Agent::new("t").tools([
            remote("exa__search", Some(("exa", "search"))).with_deferred(true),
            remote("exa__crawl", Some(("exa", "crawl"))).with_deferred(true),
        ]);
        let agent = match hide_first {
            true => agent
                .hooks(policy.hide_denied())
                .hooks(manifatura_kit::catalog()),
            false => agent
                .hooks(manifatura_kit::catalog())
                .hooks(policy.hide_denied()),
        };
        let rt = Runtime::builder()
            .provider(manifatura_kit::CatalogProvider::new(p.clone()))
            .model("m")
            .runner(Actions::new().journal(MemoryJournal::new()))
            .build();
        let session = rt.session(&agent, SessionId::from("s"));
        session.prompt("go").await.unwrap().wait().await.unwrap();
        let reqs = p.requests();
        let search = reqs[0]
            .tools
            .iter()
            .find(|t| t.name == "find_tools")
            .unwrap();
        assert!(
            search.description.contains("exa (1 tool)"),
            "{hide_first}: {}",
            search.description
        );
        let found = results_of(&reqs[1]);
        assert!(!found.0.contains("exa__crawl"), "{hide_first}: {}", found.0);
        let ran: Vec<_> = reqs[2]
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                Content::ToolResult { is_error, .. } => Some(*is_error),
                _ => None,
            })
            .collect();
        assert_eq!(
            ran,
            [false, true],
            "{hide_first}: running a hidden tool fails"
        );
    }
}

/// The output of the first tool result in `req`, and whether it is an error.
fn results_of(req: &manifatura_core::ModelRequest) -> (String, bool) {
    req.messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_place_whose_rules_could_not_allow_the_call_is_not_offered() {
    let escalated =
        |c: &Action, _: Context<'_>| c.input["sandbox_permissions"] == "require_escalated";
    let saved = Arc::new(Mutex::new(Vec::new()));
    let s = saved.clone();
    let policy = Policy::new()
        .rules(".rho/config.local.toml", &Rules::default())
        .unwrap()
        .limit(".rho/config.local.toml", escalated)
        .grant_in("in this workspace", ".rho/config.local.toml")
        .grant_in("everywhere", "config.toml")
        .on_grant(move |r, place| {
            s.lock()
                .unwrap()
                .push(format!("{r} @ {}", place.unwrap_or("-")))
        });
    let approvals = Approvals::new();
    let asked = answer_with(
        &approvals,
        vec![Answer::AllowAndRemember, Answer::AllowAndRemember],
    );
    let tool = Tool::new("exec_command", "Runs a command.")
        .run_json(json!({"type": "object"}), |i, _| async move {
            Ok(format!("ran {}", i["cmd"]))
        });
    let p = ScriptedProvider::new()
        .call(
            "exec_command",
            json!({"cmd": "az account show", "sandbox_permissions": "require_escalated"}),
        )
        .call("exec_command", json!({"cmd": "npm run build"}))
        .text("done");
    let rt = Runtime::builder()
        .provider(p)
        .model("m")
        .runner(Actions::new().journal(MemoryJournal::new()))
        .build();
    let agent = Agent::new("t").tool(&tool).hooks(policy.hooks(&approvals));
    let session = rt.session(&agent, SessionId::from("s"));
    session.prompt("go").await.unwrap().wait().await.unwrap();
    let asked = asked.lock().unwrap();
    assert_eq!(
        asked[0].places,
        ["everywhere"],
        "the workspace file cannot let a command out"
    );
    assert_eq!(asked[1].places, ["in this workspace", "everywhere"]);
    assert_eq!(
        *saved.lock().unwrap(),
        [
            "exec_command(az) @ everywhere",
            "exec_command(npm run build) @ in this workspace",
        ],
        "plain remember keeps it in the first place offered"
    );
    let sources: Vec<Option<String>> = policy.list().into_iter().map(|e| e.source).collect();
    assert_eq!(
        sources,
        [
            Some("config.toml".to_string()),
            Some(".rho/config.local.toml".to_string())
        ],
        "a remembered rule joins as its place's source, limits and all"
    );
}

#[test]
fn replacing_a_source_swaps_its_rules_and_keeps_them_on_an_error() {
    let first: Rules = serde_json::from_value(json!({ "deny": ["look"] })).unwrap();
    let second: Rules = serde_json::from_value(json!({ "allow": ["look"] })).unwrap();
    let bad: Rules = serde_json::from_value(json!({ "allow": ["two words"] })).unwrap();
    let p = Policy::new()
        .rules("project", &first)
        .unwrap()
        .rule(Rule::action("other"), Effect::Allow);
    p.replace_source("project", &second).unwrap();
    assert_eq!(decide(&p, &call("look", json!({}))), Effect::Allow);
    assert!(p.replace_source("project", &bad).is_err());
    assert_eq!(decide(&p, &call("look", json!({}))), Effect::Allow);
    assert_eq!(p.list().len(), 2, "rules from elsewhere stay");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_alias_serves_both_hooks() {
    let rules: Rules = serde_json::from_value(json!({ "deny": ["svc:look"] })).unwrap();
    let policy = Policy::new()
        .rules("config.toml", &rules)
        .unwrap()
        .tool_alias(|t| Some(format!("svc:{}", t.name())));
    let agent = Agent::new("t")
        .tools([remote("look", None), remote("grep", None)])
        .hooks(policy.hide_denied())
        .hooks(policy.hooks(&Approvals::new()));
    assert_eq!(offered(agent, 1, |_| {}).await[0], ["grep"]);
}

/// Whether `call` is a command line starting with `prefix`.
fn starts(call: &Action, prefix: &str) -> bool {
    call.input["cmd"]
        .as_str()
        .is_some_and(|l| l.starts_with(prefix))
}

#[test]
fn a_guard_asks_before_allow_rules_and_defaults_but_after_deny() {
    let rules: Rules = serde_json::from_value(json!({
        "allow": ["exec_command(rm)", "exec_command(git push)"],
        "deny": ["exec_command(git push --mirror)"]
    }))
    .unwrap();
    let p = Policy::new()
        .rules("test", &rules)
        .unwrap()
        .guard("deletes files", |c, _| starts(c, "rm"))
        .guard("pushes", |c, _| starts(c, "git push"))
        .default_for("exec_command", Effect::Allow);
    let v = p.decide(&cmd("rm -rf build"), Context::new(&SessionId::from("s")));
    assert_eq!(v.effect, Effect::Ask, "an allow rule does not pass a guard");
    assert_eq!(v.guard.as_deref(), Some("deletes files"));
    assert!(v.grants.is_empty());
    assert_eq!(
        decide(&p, &cmd("git push --mirror")),
        Effect::Deny,
        "deny decides first"
    );
    assert_eq!(decide(&p, &cmd("git push origin")), Effect::Ask);
    assert_eq!(decide(&p, &cmd("ls")), Effect::Allow, "unguarded");
    assert_eq!(p.guards(), ["deletes files", "pushes"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guard_asks_whatever_the_rules_allow_and_offers_nothing_to_remember() {
    let saved = Arc::new(Mutex::new(Vec::new()));
    let s = saved.clone();
    let policy = Policy::new()
        .rule(Rule::resource("exec_command", "rm"), Effect::Allow)
        .guard("deletes files", |c, _| starts(c, "rm -r"))
        .on_grant(move |r, _| s.lock().unwrap().push(r.to_string()));
    let approvals = Approvals::new();
    let asked = answer_with(
        &approvals,
        vec![Answer::AllowAndRemember, Answer::Deny(None)],
    );
    let results = run(
        &policy,
        &approvals,
        &["rm -r a", "rm -r a", "rm -r b", "rm c"],
    )
    .await;
    let ran: Vec<bool> = results.iter().map(|(_, error)| !error).collect();
    assert_eq!(ran, [true, true, false, true], "{results:?}");
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 2, "the same call again holds for the session");
    assert!(asked.iter().all(|r| r.grants.is_empty()));
    assert_eq!(asked[0].reason.as_deref(), Some("deletes files"));
    assert!(saved.lock().unwrap().is_empty(), "nothing is remembered");
}

fn fetch(url: &str) -> Action {
    call("web_fetch", json!({ "url": url }))
}

fn hosts() -> Policy {
    Policy::new().resources("web_fetch", manifatura_policy::Resources::host("url"))
}

#[test]
fn host_rules_match_a_host_or_its_subdomains() {
    let p = hosts()
        .rule(Rule::resource("web_fetch", "docs.rs"), Effect::Allow)
        .rule(Rule::resource("web_fetch", "*.github.com"), Effect::Allow)
        .rule(Rule::resource("web_fetch", "evil.example"), Effect::Deny);
    assert_eq!(decide(&p, &fetch("https://docs.rs/serde")), Effect::Allow);
    assert_eq!(decide(&p, &fetch("https://DOCS.rs./x")), Effect::Allow);
    assert_eq!(
        decide(&p, &fetch("https://api.github.com/repos")),
        Effect::Allow
    );
    assert_eq!(
        decide(&p, &fetch("https://github.com/")),
        Effect::Ask,
        "`*.github.com` is its subdomains only"
    );
    assert_eq!(decide(&p, &fetch("https://notgithub.com/")), Effect::Ask);
    assert_eq!(
        decide(&p, &fetch("https://user@docs.rs.evil.example:8443/")),
        Effect::Ask,
        "the host is read, not the text"
    );
    assert_eq!(decide(&p, &fetch("http://evil.example/")), Effect::Deny);
    assert_eq!(
        decide(&p, &fetch("not a url")),
        Effect::Ask,
        "an unreadable action is never allowed by its resources"
    );
}

#[test]
fn asking_about_a_host_offers_the_host_as_a_grant() {
    let p = hosts();
    let v = p.decide(
        &fetch("https://docs.rs/serde"),
        Context::new(&SessionId::from("s")),
    );
    assert_eq!(v.effect, Effect::Ask);
    assert_eq!(v.grants, [Rule::resource("web_fetch", "docs.rs")]);
    let v = p.decide(&fetch("nope"), Context::new(&SessionId::from("s")));
    assert!(
        v.grants.is_empty(),
        "nothing to grant when nothing was read"
    );
}

#[test]
fn glob_rules_match_paths_within_and_across_segments() {
    let p = Policy::new()
        .resources("edit", manifatura_policy::Resources::glob("path"))
        .rule(Rule::resource("edit", "src/**/*.rs"), Effect::Allow)
        .rule(Rule::resource("edit", "*.lock"), Effect::Deny);
    let edit = |path: &str| call("edit", json!({ "path": path }));
    assert_eq!(decide(&p, &edit("src/lib.rs")), Effect::Allow);
    assert_eq!(decide(&p, &edit("src/a/b.rs")), Effect::Allow);
    assert_eq!(decide(&p, &edit("tests/a.rs")), Effect::Ask);
    assert_eq!(decide(&p, &edit("Cargo.lock")), Effect::Deny);
    assert_eq!(
        decide(&p, &edit("sub/Cargo.lock")),
        Effect::Ask,
        "`*` stays in one segment"
    );
    let v = p.decide(&edit("tests/a.rs"), Context::new(&SessionId::from("s")));
    assert_eq!(v.grants, [Rule::resource("edit", "tests/a.rs")]);
}

#[test]
fn an_apps_own_resources_read_several_and_each_must_be_allowed() {
    // A tool that copies between hosts acts on both.
    let both = manifatura_policy::Resources::new(
        |a| {
            Some(vec![
                a.input["from"].as_str()?.to_owned(),
                a.input["to"].as_str()?.to_owned(),
            ])
        },
        |pattern, host| pattern == host,
    );
    let p = Policy::new()
        .resources("copy", both)
        .rule(Rule::resource("copy", "a.example"), Effect::Allow)
        .rule(Rule::resource("copy", "b.example"), Effect::Allow)
        .rule(Rule::resource("copy", "x.example"), Effect::Ask);
    let copy = |from: &str, to: &str| call("copy", json!({ "from": from, "to": to }));
    assert_eq!(decide(&p, &copy("a.example", "b.example")), Effect::Allow);
    assert_eq!(decide(&p, &copy("a.example", "c.example")), Effect::Ask);
    assert_eq!(decide(&p, &copy("a.example", "x.example")), Effect::Ask);
    assert_eq!(
        decide(&p, &call("copy", json!({ "from": "a.example" }))),
        Effect::Ask,
        "unreadable"
    );
    let v = p.decide(
        &copy("a.example", "c.example"),
        Context::new(&SessionId::from("s")),
    );
    assert!(v.grants.is_empty(), "no grant without `Resources::grant`");
}

#[test]
fn a_grant_the_asking_code_proposes_is_offered_when_it_covers_the_action() {
    let p = hosts();
    let s = SessionId::from("s");
    let proposed = fetch("https://api.github.com/x").grant(["*.github.com"]);
    assert_eq!(
        p.decide(&proposed, Context::new(&s)).grants,
        [Rule::resource("web_fetch", "*.github.com")]
    );
    // One that would not allow it next time is not offered: the policy's own is.
    let off = fetch("https://docs.rs/x").grant(["*.github.com"]);
    assert_eq!(
        p.decide(&off, Context::new(&s)).grants,
        [Rule::resource("web_fetch", "docs.rs")]
    );
}

#[test]
fn rules_about_resources_never_match_an_action_without_resources() {
    let p = Policy::new().rule(Rule::resource("connect", "docs.rs"), Effect::Allow);
    let connect = Action::new("connect", json!({ "url": "https://docs.rs" }));
    assert_eq!(decide(&p, &connect), Effect::Ask);
    assert_eq!(p.resource_actions(), ["exec_command"]);
    let p = p.resources("connect", manifatura_policy::Resources::host("url"));
    assert_eq!(decide(&p, &connect), Effect::Allow);
    assert_eq!(p.resource_actions(), ["exec_command", "connect"]);
}

/// A tool that asks the session's hooks before it connects to `url`.
fn connector() -> Tool {
    Tool::new("open", "Opens a URL.").run_json(
        json!({"type":"object","properties":{"url":{"type":"string"}}}),
        |input, cx| async move {
            let url = input["url"].as_str().unwrap_or_default().to_owned();
            let connect =
                Action::new("connect", json!({ "url": url })).summary(format!("connect to {url}"));
            match manifatura_actions::authorize(&cx, connect).await {
                Authorization::Allow => Ok(format!("connected to {url}")),
                Authorization::Deny(why) => Err(manifatura_core::ToolError::msg(why)),
                other => Err(manifatura_core::ToolError::msg(format!("{other:?}"))),
            }
        },
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_is_authorized_by_rules_on_what_it_does_and_a_grant_holds_after() {
    let approvals = Approvals::new();
    let saved = Arc::new(Mutex::new(Vec::new()));
    let s = saved.clone();
    let policy = Policy::new()
        .resources("connect", manifatura_policy::Resources::host("url"))
        .rule(Rule::resource("connect", "*.internal"), Effect::Deny)
        .default_for("connect", Effect::Ask)
        // The call itself is allowed; what it connects to is decided by the rules.
        .default_for("open", Effect::Allow)
        .on_grant(move |r, _| s.lock().unwrap().push(r.to_string()));
    let agent = Agent::new("t")
        .tool(connector())
        .hooks(policy.hooks(&approvals));
    let p = ScriptedProvider::new()
        .call("open", json!({"url": "https://db.internal/"}))
        .call("open", json!({"url": "https://docs.rs/a"}))
        .call("open", json!({"url": "https://docs.rs/b"}))
        .text("ok");
    let rt = Runtime::builder()
        .provider(Arc::new(p))
        .runner(Actions::new().journal(MemoryJournal::new()))
        .build();
    let session = rt.session(&agent, SessionId::new());
    let asked = answer_with(&approvals, vec![Answer::AllowAndRemember]);
    session.prompt("go").await.unwrap().wait().await.unwrap();
    let asked = asked.lock().unwrap().clone();
    // Only docs.rs asked, offering the host; the grant then allowed the second call to it.
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(
        asked[0].action.summary.as_deref(),
        Some("connect to https://docs.rs/a")
    );
    assert_eq!(asked[0].grants, ["connect(docs.rs)"]);
    assert_eq!(*saved.lock().unwrap(), ["connect(docs.rs)"]);
    let results = results_in(&session).await;
    assert_eq!(
        results,
        [
            (
                "the policy denies connect to https://db.internal/ (rule `connect(*.internal)`)"
                    .to_owned(),
                true
            ),
            ("connected to https://docs.rs/a".to_owned(), false),
            ("connected to https://docs.rs/b".to_owned(), false),
        ]
    );
}

/// The tool results in `session`'s history, in order.
async fn results_in(session: &manifatura_core::Session) -> Vec<(String, bool)> {
    session
        .history()
        .await
        .unwrap()
        .iter()
        .flat_map(|m| m.content.clone())
        .filter_map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => Some((output, is_error)),
            _ => None,
        })
        .collect()
}
