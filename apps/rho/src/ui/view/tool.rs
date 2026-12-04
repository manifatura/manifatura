//! The tools the transcript knows by name, and how it names each: one table, instead of a match per place.

use ratatui::style::Color;

use super::super::theme::Theme;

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

/// How the transcript names a kind: its block's word, its title in a line, what is said while it runs, and
/// what its results count.
struct Names {
    word: &'static str,
    title: &'static str,
    running: Option<&'static str>,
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
        let names = |word, title, running, units| Names {
            word,
            title,
            running,
            units,
        };
        let lines = ("line", "lines");
        Some(match self {
            Self::Read => names("read", "Read", Some("Reading"), lines),
            Self::Grep => names("search", "Search", Some("Searching"), ("match", "matches")),
            Self::Glob => names("find", "Find", Some("Finding"), ("path", "paths")),
            Self::Exec => names("run", "Run", Some("Running"), lines),
            Self::Stdin => names("input", "Input", Some("Waiting on"), lines),
            Self::Patch => names("edit", "Patch", Some("Patching"), lines),
            Self::Plan => names("plan", "Plan", None, lines),
            Self::Skill => names("skill", "Skill", None, lines),
            Self::FindTools => names("tools", "Find tools", None, lines),
            Self::RunTool => names("run_tool", "Tool", None, lines),
            Self::Task | Self::Other => return None,
        })
    }

    /// Whether it only looks: reads and searches, which the transcript groups.
    pub(crate) fn looks(self) -> bool {
        matches!(self, Self::Read | Self::Grep | Self::Glob)
    }

    /// Whether it runs or feeds a command.
    pub(crate) fn command(self) -> bool {
        matches!(self, Self::Exec | Self::Stdin)
    }

    /// Its block's word, `read`, `search`, `run`, and colour; `None` for a tool without one of its own.
    pub(crate) fn word(self, theme: &Theme) -> Option<(&'static str, Color)> {
        let colour = match self {
            Self::Exec | Self::Stdin => theme.ok,
            Self::Patch => theme.accent,
            Self::Plan => theme.agent,
            _ => theme.info,
        };
        self.names().map(|n| (n.word, colour))
    }

    /// How it is named in a line, `Search`.
    pub(crate) fn title(self) -> Option<&'static str> {
        self.names().map(|n| n.title)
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
