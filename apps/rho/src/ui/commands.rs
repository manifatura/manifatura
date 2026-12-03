//! Built-in slash commands and the suggestions that match a line of input.

use manifatura::skills::Skill;

use super::Verbosity;

/// The commands, their argument and what they do, for completion and `/help`.
pub(super) const COMMANDS: &[(&str, &str, &str)] = &[
    ("/connect", "", "choose a provider and connection method"),
    ("/new", "", "start a new session"),
    (
        "/sessions",
        "",
        "resume or delete this directory's sessions",
    ),
    (
        "/rewind",
        "",
        "go back to before a message: the code, the conversation or both",
    ),
    (
        "/models",
        "",
        "choose the model and effort, for this session and new ones",
    ),
    (
        "/effort",
        "",
        "how much the model reasons, for this session and new ones",
    ),
    (
        "/tasks",
        "",
        "the background commands and subagents: their output, their transcripts",
    ),
    ("/kill", "<id>", "stop a background command"),
    ("/rules", "", "the approval rules and where they are kept"),
    (
        "/trust",
        "[off]",
        "apply this workspace's allow and read_only rules, or stop",
    ),
    ("/status", "", "model, session, sandbox and plan"),
    (
        "/mcp",
        "",
        "manage MCP servers (Tab switches workspace/global); /mcp grants lists approvals",
    ),
    (
        "/skills",
        "",
        "turn skills off here or change model discovery; use one with /skill:name",
    ),
    ("/help", "", "what the keys and commands do"),
    (
        "/theme",
        "[name]",
        "list themes or switch to a built-in or custom theme",
    ),
    (
        "/sidebar",
        "",
        "show or hide the sidebar: plan, changes, tasks, servers (Ctrl-B)",
    ),
    (
        "/verbosity",
        "[level]",
        "how much of each call shows: normal or verbose",
    ),
    ("/exit", "", "quit rho"),
    ("/quit", "", "quit rho"),
];

/// One way to complete what is typed.
#[derive(Clone, Debug)]
pub(super) struct Completion {
    /// The input it becomes.
    pub(super) text: String,
    pub(super) label: String,
    pub(super) about: String,
    /// The list's group for it: commands, agents, skills, or the command whose argument it is.
    pub(super) group: &'static str,
    /// Whether Enter on it runs it straight away (it needs no argument).
    pub(super) runs: bool,
}

/// What a one-line input could complete to: the commands, agents and skills it begins, or a command's argument.
pub(super) fn completions(
    line: &str,
    agents: &[(String, String)],
    skills: &[Skill],
    choices: &[(&str, Vec<(String, String)>)],
) -> Vec<Completion> {
    if !line.starts_with('/') {
        return Vec::new();
    }
    // A command's argument from a short list: `/effort high`, `/theme light`.
    for (command, options) in choices {
        if let Some(partial) = line
            .strip_prefix(command)
            .and_then(|rest| rest.strip_prefix(' '))
        {
            let partial = partial.trim().to_lowercase();
            return options
                .iter()
                .filter(|(option, _)| option.starts_with(&partial) && *option != partial)
                .map(|(option, about)| Completion {
                    text: format!("{command} {option}"),
                    label: option.clone(),
                    about: about.clone(),
                    group: "options",
                    runs: true,
                })
                .collect();
        }
    }
    if line.contains(' ') {
        return Vec::new();
    }
    COMMANDS
        .iter()
        .filter(|(name, ..)| name.starts_with(line))
        .map(|(name, argument, about)| Completion {
            text: match argument.is_empty() {
                true => (*name).to_owned(),
                false => format!("{name} "),
            },
            label: format!("{name} {argument}").trim_end().to_owned(),
            about: (*about).to_owned(),
            group: "commands",
            runs: argument.is_empty(),
        })
        .chain(
            agents
                .iter()
                .map(|(agent, about)| (format!("/{agent}"), about))
                .filter(|(name, _)| name.starts_with(line) && !is_command(name))
                .map(|(name, about)| Completion {
                    text: format!("{name} "),
                    label: format!("{name} <task>"),
                    about: about.clone(),
                    group: "agents",
                    runs: false,
                }),
        )
        .chain(
            skills
                .iter()
                .map(|skill| (format!("/skill:{}", skill.name), skill))
                .filter(|(name, _)| name.starts_with(line))
                .map(|(name, skill)| Completion {
                    text: format!("{name} "),
                    label: format!("{name} [request]"),
                    about: skill.description.clone(),
                    group: "skills",
                    runs: false,
                }),
        )
        .collect()
}

/// Whether `name` is one of the chat's own commands, which come before a skill of the same name.
pub(super) fn is_command(name: &str) -> bool {
    COMMANDS.iter().any(|(command, ..)| *command == name)
}

/// What `/verbosity` completes to.
pub(super) fn verbosity_choices() -> Vec<(String, String)> {
    Verbosity::ALL
        .iter()
        .map(|(_, name, about)| ((*name).to_owned(), (*about).to_owned()))
        .collect()
}
