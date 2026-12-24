//! The tools the transcript knows by name, and how it names each: one table, instead of a match per place.

/// A tool the transcript shows its own way; any other is [`Other`](ToolKind::Other).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolKind {
    Read,
    Grep,
    Glob,
    Exec,
    Stdin,
    Patch,
    Plan,
    Skill,
    FindTools,
    RunTool,
    Task,
    Other,
}

/// How the transcript names a kind: its block's word, its title in a line, what is said while it runs and
/// after, and what its results count.
struct Names {
    word: &'static str,
    title: &'static str,
    running: Option<&'static str>,
    done: Option<&'static str>,
    units: (&'static str, &'static str),
}

impl ToolKind {
    pub(crate) fn of(name: &str) -> Self {
        match name {
            "read" => Self::Read,
            "grep" => Self::Grep,
            "glob" => Self::Glob,
            "exec_command" => Self::Exec,
            "write_stdin" => Self::Stdin,
            "apply_patch" => Self::Patch,
            "update_plan" => Self::Plan,
            "skill" => Self::Skill,
            "find_tools" => Self::FindTools,
            "run_tool" => Self::RunTool,
            "task" => Self::Task,
            _ => Self::Other,
        }
    }

    fn names(self) -> Option<Names> {
        let names = |word, title, running, done, units| Names {
            word,
            title,
            running,
            done,
            units,
        };
        let lines = ("line", "lines");
        Some(match self {
            Self::Read => names("read", "Read", Some("Reading"), Some("Read"), lines),
            Self::Grep => names(
                "search",
                "Search",
                Some("Searching"),
                Some("Searched"),
                ("match", "matches"),
            ),
            Self::Glob => names(
                "find",
                "Find",
                Some("Finding"),
                Some("Searched"),
                ("path", "paths"),
            ),
            Self::Exec => names("run", "Run", Some("Running"), Some("Ran"), lines),
            Self::Stdin => names("input", "Input", Some("Waiting on"), Some("Sent"), lines),
            Self::Patch => names("edit", "Patch", Some("Patching"), Some("Edited"), lines),
            Self::Plan => names("plan", "Plan", None, None, lines),
            Self::Skill => names(
                "skill",
                "Skill",
                Some("Loading skill"),
                Some("Loaded skill"),
                lines,
            ),
            Self::FindTools => names(
                "tools",
                "Find tools",
                Some("Finding tools"),
                Some("Found tools"),
                lines,
            ),
            Self::RunTool => names("run_tool", "Tool", None, None, lines),
            Self::Task | Self::Other => return None,
        })
    }

    /// Whether it runs or feeds a command.
    pub(crate) fn command(self) -> bool {
        matches!(self, Self::Exec | Self::Stdin)
    }

    pub(crate) fn word(self) -> Option<&'static str> {
        self.names().map(|n| n.word)
    }

    /// How it is named in a line, `Search`.
    pub(crate) fn title(self) -> Option<&'static str> {
        self.names().map(|n| n.title)
    }

    /// What is said once it is done, `Searched`.
    pub(crate) fn done(self) -> Option<&'static str> {
        self.names().and_then(|n| n.done)
    }

    /// What is said while it runs, `Searching`.
    pub(crate) fn running(self) -> Option<&'static str> {
        self.names().and_then(|n| n.running)
    }

    /// What its results count, one and many: `match`, `matches`.
    pub(crate) fn units(self) -> (&'static str, &'static str) {
        self.names().map_or(("line", "lines"), |n| n.units)
    }
}
