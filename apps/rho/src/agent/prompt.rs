//! The system prompt: rho's own instructions or your `system.md`, then the tools' guidelines, the context files,
//! the skills, the directory and the date.

use std::path::{Path, PathBuf};

use manifatura::kit::context::{ContextFile, SystemPrompt};
use manifatura::skills::{SkillSet, SystemPromptExt};
use manifatura::{Env, Tool};

use super::Prepared;

/// Who the agent is and how it works. The tools' guidelines, the `AGENTS.md` files, the directory and the date
/// follow it.
pub(crate) const BASE: &str = include_str!("../system.md");

/// The file in rho's config directory that replaces [`BASE`].
pub(crate) const SYSTEM_FILE: &str = "system.md";

/// What the prompt starts with: your `system.md` in rho's config directory, else rho's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Base {
    pub(crate) text: String,
    /// Your file, when it replaces rho's own.
    pub(crate) file: Option<PathBuf>,
}

impl Base {
    pub(crate) fn built_in() -> Self {
        Self {
            text: BASE.trim().to_owned(),
            file: None,
        }
    }

    /// `system.md` in `dir` when it has text, else rho's own; with why a file there was passed over.
    pub(crate) fn load(dir: &Path) -> (Self, Option<String>) {
        let path = dir.join(SYSTEM_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) if !text.trim().is_empty() => (
                Self {
                    text: text.trim().to_owned(),
                    file: Some(path),
                },
                None,
            ),
            Ok(_) => (
                Self::built_in(),
                Some(format!(
                    "{} is empty; using rho's own instructions",
                    path.display()
                )),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::built_in(), None),
            Err(e) => (
                Self::built_in(),
                Some(format!(
                    "could not read {}: {e}; using rho's own instructions",
                    path.display()
                )),
            ),
        }
    }
}

/// The system prompt: rho's instructions, the tools' guidelines, the context files, the skills the model may
/// load, the directory and the date.
pub(super) fn instructions(
    base: &str,
    tools: &[Tool],
    files: &[ContextFile],
    skills: &SkillSet,
    env: &dyn Env,
) -> String {
    let prompt = SystemPrompt::new(base)
        .tools(tools)
        .context_files(files)
        .skills(skills);
    finish(prompt, env.cwd(), env.temp_dir())
}

pub(super) fn finish(prompt: SystemPrompt, cwd: &Path, scratch: &Path) -> String {
    prompt
        .cwd(cwd)
        .fact("Scratch directory", scratch.display().to_string())
        .date(today())
        .build()
}

impl Prepared {
    /// Reads `system.md` in `dir` again, for a new session, and rebuilds the prompt if it changed. Returns why a
    /// file there was passed over, and the base now in use when it changed.
    pub(crate) fn refresh_base(&mut self, dir: &Path) -> (Option<String>, Option<&Base>) {
        let (base, problem) = Base::load(dir);
        if base == self.base {
            return (problem, None);
        }
        self.base = base;
        let text = instructions(
            &self.base.text,
            self.agent.tool_list(),
            &self.context,
            &self.skills,
            self.env.as_ref(),
        );
        self.agent = self.agent.clone().with_instructions(text);
        (problem, Some(&self.base))
    }
}

/// Today's local date, for the system prompt. Day granularity keeps the prompt the same all day, so the
/// provider's prompt cache stays warm.
fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::SessionId;
    use manifatura::kit::agents::Definition;
    use manifatura::kit::task::{Subagent, Task};
    use manifatura::tools::Local;

    #[test]
    fn your_system_md_replaces_rhos_own_instructions() {
        let dir = std::env::temp_dir().join(format!("rho-base-{}", SessionId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(Base::load(&dir), (Base::built_in(), None), "no file");

        let path = dir.join(SYSTEM_FILE);
        std::fs::write(&path, "\n  You are terse.\n").unwrap();
        let (base, problem) = Base::load(&dir);
        assert_eq!(base.text, "You are terse.");
        assert_eq!(base.file.as_deref(), Some(path.as_path()));
        assert!(problem.is_none());
        let env = Local::new(&dir).unwrap();
        let prompt = instructions(&base.text, &[], &[], &SkillSet::default(), &env);
        assert!(prompt.contains(&format!("Scratch directory: {}", env.temp_dir().display())));
        assert!(prompt.starts_with("You are terse."), "{prompt}");
        assert!(!prompt.contains("You are rho"));

        std::fs::write(&path, " \n").unwrap();
        let (base, problem) = Base::load(&dir);
        assert_eq!(base, Base::built_in());
        assert!(problem.unwrap().contains("is empty"));

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let (base, problem) = Base::load(&dir);
        assert_eq!(base, Base::built_in());
        assert!(problem.unwrap().contains("could not read"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn with_subagents_the_prompt_says_to_keep_what_their_reports_found() {
        let env = Local::new(".").unwrap();
        let tools = vec![manifatura::tools::read()];
        let without = instructions(BASE, &tools, &[], &SkillSet::default(), &env);
        assert!(
            !without.contains("A report is evidence"),
            "no subagents, no guidance"
        );
        assert!(
            without.contains("a row for each item") && without.contains("does not replace it"),
            "every answer keeps a table of affected items"
        );
        let def =
            Definition::parse("---\nname: investigator\ndescription: Investigates.\n---\nBody.\n")
                .unwrap();
        let mut with = tools.clone();
        with.push(Task::new([Subagent::from_definition(def)]).tool());
        let prompt = instructions(BASE, &with, &[], &SkillSet::default(), &env);
        assert!(
            prompt.contains("a table of what was affected")
                && prompt.contains("\"several services\""),
            "{prompt}"
        );
    }
}
