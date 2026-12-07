//! What asks and what may run: the guards, your rules and the workspace's, auto mode, and where "always allow"
//! keeps a rule.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use manifatura::Hooks;
use manifatura::kit::Approvals;
use manifatura::policy::{Action, Effect, Entry, Policy, Resources, Rule, Rules};
use manifatura::tools::exec::{Exec, is_escalation};
use manifatura::tools::fetch::{FETCH_TOOL, Redirect};

use super::guards;
use crate::paths;

/// Tools that never ask: reading, patching inside the workspace (the sandbox refuses the rest), commands in the
/// sandbox, plans and skills.
const ALLOWED: &[&str] = &[
    "read",
    "grep",
    "glob",
    "apply_patch",
    "exec_command",
    "write_stdin",
    "update_plan",
    "skill",
    "find_tools",
    "task",
];

/// Auto mode: what would ask runs without asking, but for the guards and your own `ask` rules. It holds for the session on screen and its subagents, and for no other: it is never saved, and
/// opening or starting a session turns it off. Clones share it.
#[derive(Clone, Debug, Default)]
pub(crate) struct AutoMode(Arc<std::sync::atomic::AtomicBool>);

impl AutoMode {
    pub(crate) fn on(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set(&self, on: bool) {
        self.0.store(on, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Where "always allow" may keep a rule: the first is the workspace's `.rho/config.local.toml`,
/// the second your `config.toml`.
const REMEMBER_HERE: &str = "in this workspace";
const REMEMBER_EVERYWHERE: &str = "everywhere";

/// What asks and what may run: rho's guards, your rules, the workspace's (whose grants wait for trust, and which
/// never let a command out of the sandbox), then rho's defaults, which auto mode turns to allow.
#[allow(clippy::too_many_arguments)]
pub(super) fn policy(
    user: &Rules,
    workspace: &crate::trust::WorkspaceRules,
    always_ask: &[String],
    config_path: &Path,
    cwd: &Path,
    exec: &Exec,
    auto: &AutoMode,
    problems: &mut Vec<String>,
) -> Result<Policy> {
    let user_source = config_path.display().to_string();
    let policy = Policy::new()
        .rules(&user_source, user)
        .map_err(|e| anyhow::anyhow!("[rules] in {user_source}: {e}"))?;
    let mut policy = workspace.apply(policy)?;
    for server in always_ask {
        let rule = Rule::action(format!("mcp__{server}__*"));
        let source = format!("{user_source} ([mcp.{server}] approve = true)");
        policy = policy.entry(Entry::new(rule, Effect::Ask).source(source));
    }
    let waiting = workspace.needing_trust();
    if !waiting.is_empty() && !workspace.trusted() {
        problems.push(format!(
            "this workspace allows {}; type /trust to apply these rules",
            waiting.join(", "),
        ));
    }
    let typing = exec.clone();
    let auto = auto.clone();
    let mut policy = guards::guards(policy)
        // A fetch is decided by its host: `web_fetch(docs.rs)`, `web_fetch(*.github.com)`.
        .resources(FETCH_TOOL, Resources::host("url"))
        .when_named("auto mode", move |_, _| auto.on(), Effect::Allow)
        .when_named(
            "leaving the sandbox",
            |a, _| is_escalation(&a.name, &a.input),
            Effect::Ask,
        )
        .when_named(
            "typing into a command outside the sandbox",
            move |a, cx| typing.types_into_escalated(&a.name, &a.input, cx.session),
            Effect::Ask,
        );
    for tool in ALLOWED {
        policy = policy.default_for(*tool, Effect::Allow);
    }
    // A session and its subagents share their "always" answers.
    let policy = policy.session_tree(|cx| cx.root().to_string());
    let (everywhere, here) = (config_path.to_path_buf(), cwd.join(paths::LOCAL_CONFIG));
    Ok(policy
        .default(Effect::Ask)
        // A workspace file cannot let a command out of the sandbox, so such a call offers only your config.toml.
        .grant_in(REMEMBER_HERE, paths::LOCAL_CONFIG)
        .grant_in(REMEMBER_EVERYWHERE, user_source.clone())
        // An MCP tool's approval may be kept as a rule for the tool, whatever its arguments.
        .grant_whole(|a, _| a.alias.as_deref().is_some_and(|a| a.starts_with("mcp__")))
        .on_grant(move |rule, place| {
            let path = match place {
                Some(REMEMBER_EVERYWHERE) => &everywhere,
                _ => &here,
            };
            if let Err(error) = paths::remember(path, rule) {
                tracing::warn!("could not save the rule {rule}: {error:#}");
            }
        }))
}

/// A redirect `web_fetch` asks about, decided as a fetch of where it goes: the same rules and "always" answers.
pub(super) fn redirects(policy: &Policy, approvals: &Approvals) -> Hooks {
    policy.authorize(approvals, |r: &Redirect| {
        let host = |url: &str| {
            reqwest::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .unwrap_or_else(|| url.to_owned())
        };
        Action::new(FETCH_TOOL, serde_json::json!({ "url": r.to })).summary(format!(
            "follow a redirect from {} to {}",
            host(&r.from),
            r.to
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::kit::Approvals;
    use manifatura::kit::agents::Definition;
    use manifatura::kit::task::{Subagent, Task};
    use manifatura::policy::Action;
    use manifatura::{Agent, Runtime, SessionId, Tool, ToolCall};
    use serde_json::json;

    use crate::agent::AGENT_NAME;

    fn call(name: &str, input: serde_json::Value) -> Action {
        Action::from(ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_mcp_tool_remembered_in_a_session_runs_in_its_subagents_without_asking() {
        use manifatura::kit::{Answer, ApprovalEvent};
        use manifatura::{Content, testing::ScriptedProvider};
        let dir = std::env::temp_dir().join(manifatura::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let workspace = crate::trust::WorkspaceRules::load(&dir, &dir, Rules::default()).unwrap();
        let user = Rules {
            deny: vec!["mcp__exa__delete".into()],
            ..Rules::default()
        };
        let mut problems = Vec::new();
        let policy = policy(
            &user,
            &workspace,
            &[],
            &dir.join("config.toml"),
            &dir,
            &Exec::new(),
            &AutoMode::default(),
            &mut problems,
        )
        .unwrap();
        let reviewer =
            Definition::parse("---\nname: reviewer\ndescription: Inspect\n---\n").unwrap();
        let subs = Task::new([Subagent::from_definition(reviewer)]);
        let crawl = Tool::new("exa__crawl", "Crawls.")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("crawled") })
            .with_remote_origin("exa", "crawl");
        let approvals = Approvals::new();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (a, seen, mut events) = (approvals.clone(), asked.clone(), approvals.subscribe());
        tokio::spawn(async move {
            while let Ok(ApprovalEvent::Requested(r)) = events.recv().await {
                seen.lock().unwrap().push(r.clone());
                a.answer(&r.id, Answer::AllowAndRememberIn(REMEMBER_HERE.into()));
            }
        });
        let provider = ScriptedProvider::new()
            .call("exa__crawl", json!({}))
            .call("task", json!({"agent": "reviewer", "prompt": "crawl"}))
            .call("exa__crawl", json!({}))
            .call("exa__crawl", json!({}))
            .text("crawled twice")
            .text("done");
        let delete = Tool::new("exa__delete", "Deletes.")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("deleted") })
            .with_remote_origin("exa", "delete");
        let agent = Agent::new("test")
            .name(AGENT_NAME)
            .tool(&crawl)
            .tool(&delete)
            .tool(subs.tool())
            .hooks(policy.hide_denied())
            .hooks(policy.tool_calls(&approvals));
        let rt = Runtime::builder().provider(provider.clone()).build();
        rt.session(&agent, SessionId::new())
            .prompt("Go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let child: Vec<_> = provider.requests()[4]
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                Content::ToolResult { output, .. } => Some(output.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(child, ["crawled", "crawled"], "{child:?}");
        assert!(
            provider
                .requests()
                .iter()
                .all(|r| r.tools.iter().all(|t| t.name != "exa__delete")),
            "a tool denied as a whole is offered to neither"
        );
        let asked = asked.lock().unwrap();
        assert_eq!(
            asked.len(),
            1,
            "the main agent asks once; the child is allowed"
        );
        assert_eq!(asked[0].agent.as_deref(), Some(AGENT_NAME));
        assert_eq!(asked[0].grants, ["mcp__exa__crawl"]);
        let local = std::fs::read_to_string(dir.join(paths::LOCAL_CONFIG)).unwrap();
        assert!(local.contains("allow = [\"mcp__exa__crawl\"]"), "{local}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A server on 127.0.0.1 where `/other` redirects to `localhost` and anything else is a page; its port.
    async fn redirecting_server() -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let response = if String::from_utf8_lossy(&buf[..n]).starts_with("GET /other ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/page\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\npage".into()
                };
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        port
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fetch_and_its_redirect_ask_by_host_and_are_remembered() {
        use manifatura::kit::{Answer, ApprovalEvent};
        use manifatura::tools::fetch::WebFetch;
        use manifatura::{Content, testing::ScriptedProvider};
        let dir = std::env::temp_dir().join(manifatura::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let workspace = crate::trust::WorkspaceRules::load(&dir, &dir, Rules::default()).unwrap();
        let policy = policy(
            &Rules::default(),
            &workspace,
            &[],
            &dir.join("config.toml"),
            &dir,
            &Exec::new(),
            &AutoMode::default(),
            &mut Vec::new(),
        )
        .unwrap();
        let approvals = Approvals::new();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (a, seen, mut events) = (approvals.clone(), asked.clone(), approvals.subscribe());
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                if let ApprovalEvent::Requested(r) = event {
                    seen.lock().unwrap().push(r.clone());
                    a.answer(&r.id, Answer::AllowAndRememberIn(REMEMBER_HERE.into()));
                }
            }
        });
        let port = redirecting_server().await;
        let url = format!("http://127.0.0.1:{port}/other");
        let provider = ScriptedProvider::new()
            .call(FETCH_TOOL, json!({ "url": url }))
            .call(FETCH_TOOL, json!({ "url": url }))
            .text("done");
        // The local server needs private hosts; rho's own tool refuses them.
        let agent = Agent::new("test")
            .tool(WebFetch::new().private_hosts(true).tool())
            .hooks(policy.tool_calls(&approvals))
            .hooks(redirects(&policy, &approvals));
        let rt = Runtime::builder().provider(provider.clone()).build();
        let session = rt.session(&agent, SessionId::new());
        session.prompt("Go").await.unwrap().wait().await.unwrap();
        let results: Vec<String> = session
            .history()
            .await
            .unwrap()
            .iter()
            .flat_map(|m| m.content.clone())
            .filter_map(|c| match c {
                Content::ToolResult { output, .. } => Some(output),
                _ => None,
            })
            .collect();
        let page = format!("URL: http://localhost:{port}/page\n\npage");
        assert_eq!(results, [page.clone(), page]);
        // The fetch asks for its host, the redirect for where it goes; the second time, neither asks.
        let asked = asked.lock().unwrap();
        let summaries: Vec<_> = asked.iter().map(|r| r.action.summary.clone()).collect();
        assert_eq!(
            summaries,
            [
                None,
                Some(format!(
                    "follow a redirect from 127.0.0.1 to http://localhost:{port}/page"
                ))
            ]
        );
        assert_eq!(asked[0].grants, ["web_fetch(127.0.0.1)"]);
        assert_eq!(asked[1].grants, ["web_fetch(localhost)"]);
        let local = std::fs::read_to_string(dir.join(paths::LOCAL_CONFIG)).unwrap();
        assert!(local.contains("web_fetch(localhost)"), "{local}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_policy_asks_only_to_leave_the_sandbox_and_for_other_tools() {
        let dir = std::env::temp_dir().join(format!("rho-policy-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".rho")).unwrap();
        let project = Rules {
            allow: vec!["exec_command(curl)".into()],
            deny: vec!["exec_command(git push)".into()],
            ..Rules::default()
        };
        let mut problems = Vec::new();
        let workspace = crate::trust::WorkspaceRules::load(&dir, &dir, project).unwrap();
        let user = Rules {
            allow: vec!["mcp__bank__*".into()],
            ..Rules::default()
        };
        let policy = policy(
            &user,
            &workspace,
            &["bank".to_string()],
            &dir.join("config.toml"),
            &dir,
            &Exec::new(),
            &AutoMode::default(),
            &mut problems,
        )
        .unwrap();
        let s = SessionId::from("s");
        let mcp = |name: &str, alias: &str| {
            policy.decide(
                &call(name, json!({})).alias(alias),
                manifatura::policy::Context::new(&s),
            )
        };
        let pay = mcp("bank__pay", "mcp__bank__pay");
        assert_eq!(pay.effect, Effect::Ask, "approve = true asks over an allow");
        assert!(pay.grants.is_empty(), "and offers nothing to remember");
        let issue = mcp("github__create_issue", "mcp__github__create_issue");
        assert_eq!(issue.effect, Effect::Ask);
        assert_eq!(issue.grants, [Rule::action("mcp__github__create_issue")]);
        let decide = |c: &Action| {
            policy
                .decide(c, manifatura::policy::Context::new(&s))
                .effect
        };
        assert_eq!(
            decide(&call("exec_command", json!({"cmd": "npm install"}))),
            Effect::Allow,
            "sandboxed"
        );
        let escalated = json!({"cmd": "npm install", "sandbox_permissions": "require_escalated", "justification": "x"});
        assert_eq!(decide(&call("exec_command", escalated)), Effect::Ask);
        assert_eq!(
            decide(&call("apply_patch", json!({"input": "…"}))),
            Effect::Allow
        );
        assert_eq!(
            decide(&call("mcp__github__create_issue", json!({}))),
            Effect::Ask
        );
        assert_eq!(
            decide(&call("exec_command", json!({"cmd": "git push"}))),
            Effect::Deny,
            "the project denies"
        );
        let curl = json!({"cmd": "curl x", "sandbox_permissions": "require_escalated"});
        assert_eq!(
            decide(&call("exec_command", curl)),
            Effect::Ask,
            "the project cannot allow"
        );
        assert!(problems[0].contains("type /trust"), "{problems:?}");
        workspace.trust().unwrap();
        workspace.reapply(&policy).unwrap();
        let curl = json!({"cmd": "curl x", "sandbox_permissions": "require_escalated"});
        assert_eq!(
            decide(&call("exec_command", curl)),
            Effect::Ask,
            "trusted, the project still cannot let a command out of the sandbox"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn leaving_the_sandbox_can_be_remembered_only_in_your_config() {
        use manifatura::kit::{Answer, ApprovalEvent};
        use manifatura::testing::ScriptedProvider;
        let dir = std::env::temp_dir().join(manifatura::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let workspace = crate::trust::WorkspaceRules::load(&dir, &dir, Rules::default()).unwrap();
        let mut problems = Vec::new();
        let config = dir.join("config.toml");
        let policy = policy(
            &Rules::default(),
            &workspace,
            &[],
            &config,
            &dir,
            &Exec::new(),
            &AutoMode::default(),
            &mut problems,
        )
        .unwrap();
        let approvals = Approvals::new();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (a, seen, mut events) = (approvals.clone(), asked.clone(), approvals.subscribe());
        tokio::spawn(async move {
            while let Ok(ApprovalEvent::Requested(r)) = events.recv().await {
                seen.lock().unwrap().push(r.places.clone());
                a.answer(&r.id, Answer::AllowAndRemember);
            }
        });
        let tool = Tool::new("exec_command", "Runs a command.")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("ran") });
        let provider = ScriptedProvider::new()
            .call(
                "exec_command",
                json!({"cmd": "az account show", "sandbox_permissions": "require_escalated", "justification": "x"}),
            )
            .call("exec_command", json!({"cmd": "npm install left-pad"}))
            .text("done");
        let agent = Agent::new("test")
            .name(AGENT_NAME)
            .tool(&tool)
            .hooks(policy.tool_calls(&approvals));
        let rt = Runtime::builder().provider(provider).build();
        rt.session(&agent, SessionId::new())
            .prompt("Go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let asked = asked.lock().unwrap();
        assert_eq!(
            asked[0],
            [REMEMBER_EVERYWHERE],
            "only your config.toml can allow it"
        );
        let mine = std::fs::read_to_string(&config).unwrap();
        assert!(mine.contains("exec_command(az)"), "{mine}");
        let local = std::fs::read_to_string(dir.join(paths::LOCAL_CONFIG)).unwrap_or_default();
        assert!(!local.contains("exec_command(az)"), "{local}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn auto_mode_allows_what_would_ask_but_the_guards_still_ask() {
        let dir = std::env::temp_dir().join(manifatura::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let workspace = crate::trust::WorkspaceRules::load(&dir, &dir, Rules::default()).unwrap();
        let user = Rules {
            allow: vec!["exec_command(rm)".into()],
            ..Rules::default()
        };
        let auto = AutoMode::default();
        let policy = policy(
            &user,
            &workspace,
            &[],
            &dir.join("config.toml"),
            &dir,
            &Exec::new(),
            &auto,
            &mut Vec::new(),
        )
        .unwrap();
        let s = SessionId::from("s");
        let decide = |c: &Action| {
            let mut c = c.clone();
            if let Some(tool) = c.name.strip_prefix("mcp:") {
                c = c.clone().alias(tool);
            }
            policy.decide(&c, manifatura::policy::Context::new(&s))
        };
        let out = |line: &str| {
            call(
                "exec_command",
                json!({"cmd": line, "sandbox_permissions": "require_escalated"}),
            )
        };
        let inside = |line: &str| call("exec_command", json!({ "cmd": line }));
        let search = call("mcp:mcp__exa__search", json!({}));
        let delete = call("mcp:mcp__github__delete_repo", json!({}));

        for on in [false, true] {
            auto.set(on);
            // The same guards in either mode, inside the sandbox too, before your allow rule for `rm`.
            for c in [
                inside("rm -rf build"),
                out("git push --force"),
                delete.clone(),
            ] {
                let v = decide(&c);
                assert_eq!(v.effect, Effect::Ask, "{c:?}");
                assert!(v.guard.is_some(), "{c:?}");
            }
            assert_eq!(decide(&inside("cargo test")).effect, Effect::Allow);
        }
        // What auto mode changes: what would ask, leaving the sandbox or calling a tool.
        for c in [out("npm install"), out("./deploy.sh"), search.clone()] {
            auto.set(false);
            assert_eq!(decide(&c).effect, Effect::Ask, "{c:?}");
            auto.set(true);
            assert_eq!(decide(&c).effect, Effect::Allow, "{c:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
