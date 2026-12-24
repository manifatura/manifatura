//! Where skills come from, which the model may see, and the gate that keeps a skill you turned off out of
//! sessions already open.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use manifatura::Agent;
use manifatura::kit::context::ContextFile;
use manifatura::skills::{AGENTS_DIR, SKILL_TOOL, SkillSet, Skills, Visibility};

use super::Prepared;
use super::prompt::instructions;
use crate::paths;

/// A local override is normal in rho. Keep the loader's other diagnostics.
pub(super) fn problems(skills: &SkillSet) -> impl Iterator<Item = &String> {
    skills
        .warnings()
        .iter()
        .filter(|w| !(w.starts_with("skill ") && w.contains(" hides ")))
}

pub(super) fn effective_visibility(
    project: &BTreeMap<String, Visibility>,
    disabled: &BTreeSet<String>,
) -> BTreeMap<String, Visibility> {
    let mut visibility = project.clone();
    visibility.extend(disabled.iter().cloned().map(|name| (name, Visibility::Off)));
    visibility
}

/// Sessions share this gate even if their catalog and tool schema were built earlier.
#[derive(Clone, Default)]
pub(super) struct LiveSkills(Arc<Mutex<BTreeSet<String>>>);

impl LiveSkills {
    pub(super) fn update(&self, skills: &SkillSet) {
        *self.0.lock().unwrap() = skills
            .skills()
            .iter()
            .filter(|s| {
                matches!(
                    skills.visibility(&s.name),
                    Visibility::On | Visibility::NameOnly
                )
            })
            .map(|s| s.name.clone())
            .collect();
    }

    pub(super) fn hooks(&self) -> manifatura::Hooks {
        use manifatura::actions::{Authorization, Authorize};
        let live = self.clone();
        manifatura::Hooks::new().on(move |event: Authorize, _| {
            let blocked = event.action.is_call()
                && event.action.name == SKILL_TOOL
                && !event
                    .action
                    .input
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| live.0.lock().unwrap().contains(name));
            async move {
                if blocked {
                    Authorization::Deny(
                        "This skill is not available to the model in this workspace.".into(),
                    )
                } else {
                    Authorization::Allow
                }
            }
        })
    }
}

impl Prepared {
    pub(crate) fn refresh_skills(&mut self) {
        self.skills = self.skills.clone().with_visibility(effective_visibility(
            &self.project_skills,
            &self.disabled_skills,
        ));
        self.live_skills.update(&self.skills);
        self.agent = with_skills(
            self.agent.clone(),
            &self.base.text,
            &self.context,
            &self.skills,
            self.env.as_ref(),
        );
    }
}

/// Update the catalog and skill tool used by new sessions.
fn with_skills(
    agent: Agent,
    base: &str,
    files: &[ContextFile],
    skills: &SkillSet,
    env: &dyn manifatura::Env,
) -> Agent {
    let agent = match skills.tool() {
        Some(tool) => agent.with_tool(tool),
        None => agent.without_tool(manifatura::skills::SKILL_TOOL),
    };
    let text = instructions(base, agent.tool_list(), files, skills, env);
    agent.with_instructions(text)
}

/// Later sources override earlier ones: shared skills, configured directories, rho's own, then project skills.
pub(super) fn skill_sources(
    home: Option<&Path>,
    config_dir: &Path,
    compat: &[paths::Compat],
    extra: &[PathBuf],
) -> Skills {
    let claude = compat.contains(&paths::Compat::Claude);
    let mut skills = Skills::new();
    if let Some(home) = home {
        if claude {
            skills = skills.dir(home.join(".claude/skills"));
        }
        skills = skills.dir(home.join(AGENTS_DIR)).home(home);
    }
    for dir in extra {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let path = match dir.strip_prefix("~") {
            Ok(rest) => {
                let Some(home) = home else { continue };
                home.join(rest)
            }
            Err(_) => config_dir.join(dir),
        };
        skills = skills.dir(path);
    }
    skills = skills.dir(config_dir.join("skills"));
    if claude {
        skills = skills.project(".claude/skills");
    }
    skills.project(AGENTS_DIR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::tools::Local;
    use manifatura::{Runtime, SessionId};
    use serde_json::json;

    #[tokio::test]
    async fn disabling_skills_blocks_an_existing_sessions_skill_tool() {
        use manifatura::{Content, skills::Skill, testing::ScriptedProvider};

        let name = "release";
        let project = BTreeMap::from([(name.into(), Visibility::NameOnly)]);
        let skills = SkillSet::of([Skill::parse(
            "---\nname: release\ndescription: Release checklist\n---\nVerify the packaged files.\n",
        )
        .unwrap()])
        .with_visibility(project.clone());
        let live = LiveSkills::default();
        live.update(&skills);
        let agent = Agent::new("test")
            .tools(skills.tool())
            .hooks(live.hooks())
            .hooks(super::super::failures::tool_results());
        let provider = ScriptedProvider::new()
            .call(SKILL_TOOL, json!({"name": name}))
            .text("done")
            .call(SKILL_TOOL, json!({"name": name}))
            .text("done");
        let runtime = Runtime::builder()
            .runner(manifatura::actions::Actions::new(
                manifatura::actions::MemoryJournal::new(),
            ))
            .provider(provider.clone())
            .build();
        let session = runtime.session(&agent, SessionId::new());
        let off = skills.clone().with_visibility(effective_visibility(
            &project,
            &BTreeSet::from([name.into()]),
        ));
        assert_eq!(off.for_user().count(), 0);
        assert!(off.tool().is_none());
        live.update(&off);
        session
            .prompt("Load it")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        live.update(&skills);
        session
            .prompt("Try again")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let requests = provider.requests();
        let results = |index: usize| {
            requests[index]
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .filter_map(|c| match c {
                    Content::ToolResult { output, .. } => Some(output.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(results(1).last().unwrap().contains("not available"));
        assert!(
            results(3)
                .last()
                .unwrap()
                .contains("Verify the packaged files.")
        );
    }

    /// A tool from the MCP server `server`.

    #[tokio::test]
    async fn project_skills_hide_yours_and_claudes_are_read_when_asked() {
        let home = std::env::temp_dir().join(format!("rho-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let skill = |dir: PathBuf, name: &str, about: &str| {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(
                dir.join(name).join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {about}\n---\nDo it.\n"),
            )
            .unwrap();
        };
        skill(home.join(".agents/skills"), "a", "Yours.");
        skill(home.join(".claude/skills"), "b", "Claude's.");
        let config_dir = home.join("custom-config/rho");
        let absolute = home.join("team/skills");
        skill(absolute.clone(), "c", "Absolute.");
        skill(absolute.clone(), "e", "Overridden.");
        skill(home.join("workflow/skills"), "d", "Shared default.");
        skill(home.join("workflow/skills"), "e", "Configured.");
        skill(config_dir.join("skills"), "d", "Rho's override.");
        skill(config_dir.join("relative-skills"), "f", "Config relative.");
        let config: paths::Config = toml::from_str(&format!(
            "skill_dirs = [{:?}, '~/workflow/skills', 'relative-skills']",
            absolute
        ))
        .unwrap();
        let project = home.join("proj");
        skill(project.join(".agents/skills"), "a", "The project's.");
        let env = Local::new(&project).unwrap();

        let found = skill_sources(Some(&home), &config_dir, &[], &config.skill_dirs)
            .load(&env)
            .await;
        let names: Vec<(&str, &str)> = found
            .skills()
            .iter()
            .map(|s| (s.name.as_str(), s.description.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("a", "The project's."),
                ("c", "Absolute."),
                ("d", "Rho's override."),
                ("e", "Configured."),
                ("f", "Config relative."),
            ]
        );
        assert!(found.warnings().iter().any(|w| w.contains("hides")));
        assert!(!problems(&found).any(|w| w.contains("hides")));

        let found = skill_sources(
            Some(&home),
            &config_dir,
            &[paths::Compat::Claude],
            &config.skill_dirs,
        )
        .load(&env)
        .await;
        assert_eq!(found.skills().len(), 6);
        let _ = std::fs::remove_dir_all(&home);
    }
}
