//! The tools every session starts with, and the MCP servers' tools as they connect and go.

use std::path::{Path, PathBuf};

use manifatura::kit::{self, context::ContextFile, context::Touch};
use manifatura::skills::{SKILL_TOOL, SkillSet};
use manifatura::tools::exec::Exec;
use manifatura::{Agent, Tool, ToolCall};

use super::prompt::instructions;
use crate::tools::command::Changes;

/// The tools every session starts with: reading and searching files, patching them, commands through `exec`, web
/// pages, and the plan.
pub(super) fn built_in(exec: &Exec, changes: &Changes) -> Vec<Tool> {
    use manifatura::tools::{glob, grep, read};
    let mut tools = vec![read(), grep(), glob(), crate::tools::apply_patch()];
    // What a command does to the files shows under it, as an edit does.
    tools.extend(exec.tools().iter().map(|tool| changes.record(tool)));
    tools.push(web_fetch());
    tools.push(crate::tools::update_plan());
    tools
}

pub(super) fn web_fetch() -> Tool {
    use manifatura::tools::fetch::{FetchLimits, OtherHost, PrivateHosts, WebFetch};
    use std::time::Duration;
    WebFetch {
        // A redirect to another host is asked about as a fetch of where it goes: the same rules decide it.
        other_host: OtherHost::Authorize,
        // Local servers are reachable; the policy asks about each host.
        private_hosts: PrivateHosts::Allow,
        user_agent: format!("rho/{}", env!("CARGO_PKG_VERSION")),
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
    .tool()
}

/// The files and directories a built-in tool call reached, for finding the `AGENTS.md` files that apply to them:
/// what `read`, `grep` and `glob` looked in, and the files a patch changed and where a command ran, which count as
/// changes.
pub(super) fn touched(call: &ToolCall) -> Vec<Touch> {
    let field = |name: &str| call.input[name].as_str().map(PathBuf::from);
    match call.name.as_str() {
        "read" | "grep" | "glob" => field("path").map(Touch::Read).into_iter().collect(),
        "exec_command" => field("workdir").map(Touch::Change).into_iter().collect(),
        "apply_patch" => call.input["input"]
            .as_str()
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                [
                    "*** Add File: ",
                    "*** Update File: ",
                    "*** Delete File: ",
                    "*** Move to: ",
                ]
                .iter()
                .find_map(|prefix| line.strip_prefix(prefix))
            })
            .map(|path| Touch::Change(PathBuf::from(path.trim())))
            .collect(),
        _ => Vec::new(),
    }
}

/// [`touched`], leaving out paths under `skip`: skill and config directories, whose own `AGENTS.md` files are about
/// maintaining them, not about the work that reads them. Relative paths are taken from `cwd`.
pub(super) fn touched_outside(call: &ToolCall, cwd: &Path, skip: &[PathBuf]) -> Vec<Touch> {
    touched(call)
        .into_iter()
        .filter(|touch| {
            let (Touch::Read(path) | Touch::Change(path)) = touch;
            let path = lexical(&cwd.join(path));
            !skip.iter().any(|dir| path.starts_with(dir))
        })
        .collect()
}

/// `path` without `.` and `..` components.
fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Every tool rho has when a subagent is built: `tools`, the task tool, and the skill and catalog tools.
pub(super) fn known(tools: &[Tool]) -> Vec<String> {
    let mut known: Vec<String> = tools.iter().map(|t| t.name().to_owned()).collect();
    known.extend(
        [
            manifatura::kit::task::TASK_TOOL,
            SKILL_TOOL,
            kit::SEARCH_TOOL,
            kit::CALL_TOOL,
        ]
        .map(str::to_owned),
    );
    known
}

/// Replace the server's tools on the agent used for new sessions and subagents. Model steps also
/// read the live connections so sessions already open can pick up changes.
pub(crate) fn with_server_tools(
    agent: Agent,
    server: &str,
    tools: &[Tool],
    base: &str,
    files: &[ContextFile],
    skills: &SkillSet,
    env: &dyn manifatura::Env,
) -> Agent {
    let old: Vec<String> = agent
        .tool_list()
        .iter()
        .filter(|tool| tool.remote_origin().is_some_and(|(s, _)| s == server))
        .map(|tool| tool.name().to_owned())
        .collect();
    let agent = old
        .iter()
        .fold(agent, |agent, name| agent.without_tool(name));
    let agent = tools
        .iter()
        .fold(agent, |agent, tool| agent.with_tool(tool));
    let text = instructions(base, agent.tool_list(), files, skills, env);
    agent.with_instructions(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn touched_by(name: &str, input: serde_json::Value) -> Vec<Touch> {
        touched(&ToolCall {
            id: "1".into(),
            name: name.into(),
            input,
        })
    }

    #[test]
    fn touched_paths_come_from_each_built_in_tools_input() {
        assert_eq!(
            touched_by("read", json!({"path": "shop/src/main.rs"})),
            [Touch::Read("shop/src/main.rs".into())]
        );
        assert_eq!(
            touched_by("grep", json!({"pattern": "x"})),
            Vec::<Touch>::new()
        );
        assert_eq!(
            touched_by("exec_command", json!({"cmd": "ls", "workdir": "/w/shop"})),
            [Touch::Change("/w/shop".into())]
        );
        assert_eq!(
            touched_by(
                "apply_patch",
                json!({"input": "*** Begin Patch\n*** Update File: a/x.rs\n*** Move to: b/x.rs\n@@\n-old\n+new\n*** Add File: c/y.md\n+# Y\n*** Delete File: d/z.txt\n*** End Patch"})
            ),
            ["a/x.rs", "b/x.rs", "c/y.md", "d/z.txt"].map(|p| Touch::Change(p.into()))
        );
        assert_eq!(
            touched_by("update_plan", json!({"plan": []})),
            Vec::<Touch>::new()
        );
    }

    #[test]
    fn skill_and_config_directories_are_left_out() {
        let skip = [
            PathBuf::from("/skills/docs"),
            PathBuf::from("/home/me/.config/rho"),
        ];
        let call = |path: &str| ToolCall {
            id: "1".into(),
            name: "read".into(),
            input: json!({"path": path}),
        };
        let kept = |path: &str| touched_outside(&call(path), Path::new("/w/shop"), &skip);
        assert_eq!(
            kept("/skills/docs/references/style.md"),
            Vec::<Touch>::new()
        );
        assert_eq!(kept("../../skills/docs/SKILL.md"), Vec::<Touch>::new());
        assert_eq!(kept("/home/me/.config/rho/AGENTS.md"), Vec::<Touch>::new());
        assert_eq!(kept("src/main.rs"), [Touch::Read("src/main.rs".into())]);
        assert_eq!(
            kept("/skills/docsite/a.md"),
            [Touch::Read("/skills/docsite/a.md".into())]
        );
    }
}
