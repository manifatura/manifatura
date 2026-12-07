//! The tools every session starts with, and the MCP servers' tools as they connect and go.

use std::path::Path;

use manifatura::kit::{self, context::ContextFile};
use manifatura::skills::{SKILL_TOOL, SkillSet};
use manifatura::tools::exec::Exec;
use manifatura::{Agent, Tool};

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
