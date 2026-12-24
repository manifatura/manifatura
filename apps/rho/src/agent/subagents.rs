//! Subagents you define: read from your config directory and the project's, each with its own rules, tools and
//! prompt.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use manifatura::Agent;
use manifatura::kit::agents::{Definition, keep_tools};
use manifatura::kit::context::{ContextFile, SystemPrompt};
use manifatura::kit::task::{Subagent, Task};
use manifatura::policy::{Policy, Rules};
use manifatura::skills::{SKILL_TOOL, SkillSet, SystemPromptExt};

use super::prompt;

/// Where a project keeps subagents of its own, beside yours in rho's config directory.
pub(crate) const PROJECT_AGENTS: &str = ".rho/agents";

/// What every subagent you define is told before its own instructions.
const AGENT_PREAMBLE: &str = include_str!("preamble.md");

/// The most model calls of a subagent whose definition sets no `max_steps`: enough for a thorough search or a
/// focused change, and a bound on one that loses its way.
const DEFAULT_MAX_STEPS: usize = 50;

/// What a subagent's own prompt holds besides its body and its tools' guidelines.
#[derive(Clone)]
pub(crate) struct PromptParts {
    /// The context files (`AGENTS.md`), for a definition with `agents_md`.
    pub(crate) files: Vec<ContextFile>,
    /// The skills, for a subagent with the skill tool.
    pub(crate) skills: SkillSet,
    pub(crate) cwd: PathBuf,
    pub(crate) scratch: PathBuf,
}

/// A defined subagent's own agent, built from its parent's when its task starts: only the tools its `tools` name,
/// and a prompt of its own: rho's subagent preamble and its body, the
/// guidelines of the tools it has, `AGENTS.md` unless it says not to, the skills when it can load them, and where
/// and when it runs. The hooks are its parent's.
fn subagent_agent(parent: Agent, definition: &Definition, parts: &PromptParts) -> Agent {
    let agent = keep_tools(parent, definition.tools.as_deref());
    let tools = agent.tool_list().to_vec();
    let body = format!("{AGENT_PREAMBLE}\n\n{}", definition.body.trim());
    let mut prompt = SystemPrompt::new(body).tools(&tools);
    if definition.agents_md {
        prompt = prompt.context_files(&parts.files);
    }
    if tools.iter().any(|t| t.name() == SKILL_TOOL) {
        prompt = prompt.skills(&parts.skills);
    }
    agent.with_instructions(prompt::finish(prompt, &parts.cwd, &parts.scratch))
}

/// A project definition replaces the entire personal definition of the same name, its rules included. A
/// definition's `rules` apply to that agent and may only ask and deny: what an agent may do is yours to grant.
/// A defined subagent is an agent of its own ([`subagent_agent`]); one with `fork` runs the session's agent, with
/// its body before the task. A `tools` name that is no tool rho has is a problem, as a likely typo.
pub(super) fn subagents(
    personal: &Path,
    project: &Path,
    policy: &Policy,
    parts: &PromptParts,
    known: &[String],
    problems: &mut Vec<String>,
) -> Task {
    let mut agents = BTreeMap::new();
    for dir in [personal, project] {
        for (path, definition) in read_agents(dir, problems) {
            tracing::debug!("subagent {} from {}", definition.name, path.display());
            agents.insert(definition.name.clone(), (path, definition));
        }
    }
    let mut list = Vec::new();
    for (name, (path, definition)) in agents {
        // An agent whose rules do not read is left out, so it never runs without them.
        if let Some(rules) = &definition.rules
            && let Err(error) = agent_rules(&name, &path, rules, policy, problems)
        {
            problems.push(format!("{}: rules: {error}", path.display()));
            continue;
        }
        for name in definition.tools.iter().flatten() {
            if !name.contains('*') && !name.starts_with("mcp__") && !known.contains(name) {
                problems.push(format!(
                    "{}: tools names `{name}`, which is no tool rho has",
                    path.display()
                ));
            }
        }
        let mut definition = definition;
        definition.max_steps = definition.max_steps.or(Some(DEFAULT_MAX_STEPS));
        let subagent = match definition.fork {
            true => {
                definition.body = format!("{AGENT_PREAMBLE}\n\n{}", definition.body.trim());
                Subagent::from_definition(definition)
            }
            false => {
                let parts = parts.clone();
                Subagent::from_definition(definition.clone()).agent(move |parent| {
                    subagent_agent(definition.agent(parent), &definition, &parts)
                })
            }
        };
        list.push(subagent);
    }
    Task::new(list)
}

/// Adds the `rules` of the agent `name`'s definition at `path` to `policy`, for that agent only, leaving out
/// what they grant.
fn agent_rules(
    name: &str,
    path: &Path,
    rules: &serde_json::Value,
    policy: &Policy,
    problems: &mut Vec<String>,
) -> Result<()> {
    let own: manifatura::policy::AgentRules = serde_json::from_value(rules.clone())?;
    let rules = Rules {
        agents: BTreeMap::from([(name.to_owned(), own)]),
        ..Rules::default()
    };
    let grants = rules.allows();
    if !grants.is_empty() {
        problems.push(format!(
            "{} allows {}: an agent's own rules may only ask and deny, so these were left out; add them under \
             [rules.agents.{name}] in your config.toml to grant them",
            path.display(),
            grants.join(", ")
        ));
    }
    for entry in rules
        .restrictions()
        .entries(&path.display().to_string())
        .map_err(anyhow::Error::msg)?
    {
        policy.add_entry(entry);
    }
    Ok(())
}

/// The agents in `dir`, one Markdown file each; a file that does not read is left out with a problem.
fn read_agents(dir: &Path, problems: &mut Vec<String>) -> Vec<(PathBuf, Definition)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "md"))
        .collect();
    paths.sort();
    let mut found = Vec::new();
    for path in paths {
        match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| Definition::parse(&text))
        {
            Ok(mut definition) => {
                // A bare model id is OpenAI's, as the registry names it.
                definition.model = definition.model.map(|m| crate::provider::qualified(&m));
                found.push((path, definition))
            }
            Err(error) => problems.push(format!("{}: {error}; left out", path.display())),
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::Tool;
    use serde_json::json;

    fn remote(server: &str, name: &str) -> Tool {
        Tool::new(format!("{server}__{name}"), "A remote tool.")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("ok") })
            .with_remote_origin(server, name)
    }

    #[test]
    fn a_defined_subagent_gets_a_prompt_of_its_own_for_the_tools_it_has() {
        let parent = Agent::new("You are rho, a coding agent.")
            .tool(manifatura::tools::read())
            .tool(crate::tools::apply_patch())
            .tool(crate::tools::update_plan())
            .tool(remote("exa", "search"))
            .tool(remote("exa", "crawl"));
        let parts = PromptParts {
            files: vec![ContextFile {
                path: PathBuf::from("/w/AGENTS.md"),
                text: "Prefer small commits.".into(),
            }],
            skills: SkillSet::default(),
            cwd: PathBuf::from("/w"),
            scratch: PathBuf::from("/scratch"),
        };
        let definition = |front: &str| {
            Definition::parse(&format!(
                "---\nname: researcher\ndescription: Researches.\n{front}---\nYou research one question.\n"
            ))
            .unwrap()
        };
        let names = |a: &Agent| -> Vec<String> {
            a.tool_list().iter().map(|t| t.name().to_owned()).collect()
        };

        let child = subagent_agent(
            parent.clone(),
            &definition("tools: [read, update_plan, \"mcp__exa__search\"]\n"),
            &parts,
        );
        assert_eq!(names(&child), ["read", "update_plan", "exa__search"]);
        let prompt = child.instructions();
        assert!(prompt.starts_with(AGENT_PREAMBLE.trim_end()), "{prompt}");
        assert!(prompt.contains("Scratch directory: /scratch"));
        assert!(prompt.contains("You research one question."), "{prompt}");
        assert!(
            !prompt.contains("You are rho, a coding agent."),
            "not the main prompt"
        );
        assert!(
            prompt.contains("Prefer small commits."),
            "AGENTS.md by default"
        );
        assert!(
            !prompt.contains("apply_patch"),
            "no guideline for a tool it lacks: {prompt}"
        );
        assert!(prompt.contains("update_plan"), "{prompt}");

        let without = subagent_agent(parent.clone(), &definition("agents_md: false\n"), &parts);
        assert!(!without.instructions().contains("Prefer small commits."));
        assert_eq!(names(&without).len(), 5, "without `tools`, all of them");
    }

    #[test]
    fn agents_are_opt_in_and_project_files_replace_personal_definitions() {
        let dir = std::env::temp_dir().join(format!("rho-agents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let personal = dir.join("personal");
        let project = dir.join(PROJECT_AGENTS);
        let mut problems = Vec::new();
        let policy = Policy::new();
        let parts = PromptParts {
            files: Vec::new(),
            skills: SkillSet::default(),
            cwd: dir.clone(),
            scratch: dir.join("scratch"),
        };
        let known = ["read".to_string(), "grep".into()];
        assert!(
            subagents(&personal, &project, &policy, &parts, &known, &mut problems)
                .list()
                .is_empty()
        );
        std::fs::create_dir_all(&personal).unwrap();
        std::fs::write(
            personal.join("reviewer.md"),
            "---\nname: reviewer\ndescription: Personal.\nrules:\n  deny: [\"mcp__slack__*\"]\n---\nReview.\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join(PROJECT_AGENTS)).unwrap();
        std::fs::write(
            dir.join(PROJECT_AGENTS).join("reviewer.md"),
            "---\nname: reviewer\ndescription: Reviews a diff.\nrules:\n  deny: [\"mcp__github__*\"]\n  allow: [\"mcp__exa__*\"]\n---\nFind bugs.\n",
        )
        .unwrap();
        std::fs::write(dir.join(PROJECT_AGENTS).join("broken.md"), "no frontmatter").unwrap();
        std::fs::write(
            dir.join(PROJECT_AGENTS).join("typo.md"),
            "---\nname: typo\ndescription: Typo.\ntools: [read, gerp, \"mcp__exa__*\"]\n---\n",
        )
        .unwrap();
        let subagents = subagents(&personal, &project, &policy, &parts, &known, &mut problems);
        assert_eq!(subagents.list().len(), 2);
        let tool = subagents.tool();
        assert_eq!(tool.name(), "task");
        let about = &tool.spec().description;
        assert!(about.contains("- reviewer: Reviews a diff."), "{about}");
        // The project's rules replace the personal ones, for the reviewer only, and grant nothing.
        let rules: Vec<String> = policy.list().iter().map(ToString::to_string).collect();
        assert_eq!(rules.len(), 1, "{rules:?}");
        assert!(
            rules[0].starts_with("`mcp__github__*` for reviewer in "),
            "{rules:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("reviewer.md allows reviewer: mcp__exa__*")),
            "{problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("broken.md")),
            "{problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("typo.md: tools names `gerp`, which is no tool rho has")),
            "{problems:?}"
        );
        assert!(
            !problems
                .iter()
                .any(|p| p.contains("names `read`") || p.contains("names `mcp__exa__*`")),
            "known names and MCP patterns pass: {problems:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
