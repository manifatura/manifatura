//! The tools every session starts with, and the MCP servers' tools as they connect and go.

use std::path::{Path, PathBuf};

use manifatura::kit::{self, context::ContextFile};
use manifatura::skills::{SKILL_TOOL, SkillSet};
use manifatura::tools::exec::Exec;
use manifatura::{Agent, Tool, ToolCall};

use super::prompt::instructions;

/// The tools every session starts with: reading and searching files, patching them, commands through `exec`, web
/// pages, and the plan.
pub(super) fn built_in(exec: &Exec) -> Vec<Tool> {
    use manifatura::tools::fetch::WebFetch;
    use manifatura::tools::{glob, grep, read};
    let mut tools = vec![read(), grep(), glob(), crate::tools::apply_patch()];
    tools.extend(exec.tools());
    tools.push(
        WebFetch::new()
            .user_agent(format!("rho/{}", env!("CARGO_PKG_VERSION")))
            .tool(),
    );
    tools.push(crate::tools::update_plan());
    tools
}

/// The files and directories a built-in tool call reached, for finding the `AGENTS.md` files that apply to them:
/// what `read`, `grep` and `glob` looked in, the files a patch changed, and where a command ran.
pub(super) fn touched(call: &ToolCall) -> Vec<PathBuf> {
    let field = |name: &str| call.input[name].as_str().map(PathBuf::from);
    match call.name.as_str() {
        "read" | "grep" | "glob" => field("path").into_iter().collect(),
        "exec_command" => field("workdir").into_iter().collect(),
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
            .map(|path| PathBuf::from(path.trim()))
            .collect(),
        _ => Vec::new(),
    }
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
    cwd: &Path,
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
    let text = instructions(base, agent.tool_list(), files, skills, cwd);
    agent.with_instructions(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn touched_by(name: &str, input: serde_json::Value) -> Vec<PathBuf> {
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
            [PathBuf::from("shop/src/main.rs")]
        );
        assert_eq!(
            touched_by("grep", json!({"pattern": "x"})),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            touched_by("exec_command", json!({"cmd": "ls", "workdir": "/w/shop"})),
            [PathBuf::from("/w/shop")]
        );
        assert_eq!(
            touched_by(
                "apply_patch",
                json!({"input": "*** Begin Patch\n*** Update File: a/x.rs\n*** Move to: b/x.rs\n@@\n-old\n+new\n*** Add File: c/y.md\n+# Y\n*** Delete File: d/z.txt\n*** End Patch"})
            ),
            ["a/x.rs", "b/x.rs", "c/y.md", "d/z.txt"].map(PathBuf::from)
        );
        assert_eq!(
            touched_by("update_plan", json!({"plan": []})),
            Vec::<PathBuf>::new()
        );
    }
}
