//! Built-in slash commands and the suggestions that match a line of input.

use manifatura::skills::Skill;

use super::*;

/// What a command waits for before it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Needs {
    /// It runs at any time.
    Nothing,
    /// The workspace open.
    Workspace,
    /// The workspace open and the agent done: what it changes would not hold under a turn.
    Idle,
}

/// A command: its name, its argument, what it does, for completion and `/help`, and what it waits for.
pub(super) struct Command {
    pub(super) name: &'static str,
    pub(super) argument: &'static str,
    pub(super) about: &'static str,
    pub(super) needs: Needs,
}

impl Command {
    const fn new(
        name: &'static str,
        argument: &'static str,
        about: &'static str,
        needs: Needs,
    ) -> Self {
        Self {
            name,
            argument,
            about,
            needs,
        }
    }

    /// As `/help` and completion show it: `/kill <id>`.
    pub(super) fn usage(&self) -> String {
        format!("{} {}", self.name, self.argument)
            .trim_end()
            .to_owned()
    }
}

/// The commands. A skill (`/skill:name`) or a subagent (`/name`) waits as [`Needs::Idle`].
pub(super) const COMMANDS: &[Command] = &[
    Command::new(
        "/connect",
        "",
        "choose a provider and connection method",
        Needs::Idle,
    ),
    Command::new("/new", "", "start a new session", Needs::Idle),
    Command::new(
        "/fork",
        "",
        "start a new session from before a message",
        Needs::Idle,
    ),
    Command::new("/rename", "", "rename the current session", Needs::Idle),
    Command::new(
        "/resume",
        "",
        "continue an interrupted or paused turn",
        Needs::Idle,
    ),
    Command::new(
        "/sessions",
        "",
        "resume or delete this directory's sessions",
        Needs::Idle,
    ),
    Command::new(
        "/rewind",
        "",
        "go back to before a message: the code, the conversation or both",
        Needs::Idle,
    ),
    Command::new(
        "/models",
        "",
        "choose the model and effort, for this session and new ones",
        Needs::Idle,
    ),
    Command::new(
        "/effort",
        "",
        "how much the model reasons, for this session and new ones",
        Needs::Idle,
    ),
    Command::new(
        "/tasks",
        "",
        "the background commands and subagents: their output, their transcripts",
        Needs::Workspace,
    ),
    Command::new(
        "/kill",
        "<id>",
        "stop a background command",
        Needs::Workspace,
    ),
    Command::new(
        "/rules",
        "",
        "the approval rules and where they are kept",
        Needs::Workspace,
    ),
    Command::new(
        "/hooks",
        "",
        "your hooks: programs run on an event, from [hooks] in config.toml",
        Needs::Workspace,
    ),
    Command::new(
        "/trust",
        "[off]",
        "apply this workspace's allow rules, or stop",
        Needs::Workspace,
    ),
    Command::new(
        "/status",
        "",
        "model, session, sandbox and plan",
        Needs::Nothing,
    ),
    Command::new(
        "/mcp",
        "",
        "manage MCP servers (Tab switches workspace/global)",
        Needs::Idle,
    ),
    Command::new(
        "/skills",
        "",
        "turn skills off here or change model discovery; use one with /skill:name",
        Needs::Idle,
    ),
    Command::new("/help", "", "what the keys and commands do", Needs::Nothing),
    Command::new(
        "/theme",
        "[name]",
        "list themes or switch to a built-in or custom theme",
        Needs::Nothing,
    ),
    Command::new(
        "/sidebar",
        "",
        "show or hide the sidebar: session, tasks, servers, skills (Ctrl-B)",
        Needs::Nothing,
    ),
    Command::new(
        "/verbosity",
        "[level]",
        "how much of each call shows: normal or verbose",
        Needs::Nothing,
    ),
    Command::new("/exit", "", "quit rho", Needs::Nothing),
    Command::new("/quit", "", "quit rho", Needs::Nothing),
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
        .filter(|command| command.name.starts_with(line))
        .map(|command| Completion {
            text: match command.argument.is_empty() {
                true => command.name.to_owned(),
                false => format!("{} ", command.name),
            },
            label: command.usage(),
            about: command.about.to_owned(),
            group: "commands",
            runs: command.argument.is_empty(),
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
    COMMANDS.iter().any(|command| command.name == name)
}

/// What `/verbosity` completes to.
pub(super) fn verbosity_choices() -> Vec<(String, String)> {
    Verbosity::ALL
        .iter()
        .map(|(_, name, about)| ((*name).to_owned(), (*about).to_owned()))
        .collect()
}

impl App {
    /// Runs a command line: the command, if what it needs is there, else what it waits for.
    pub(super) async fn command(&mut self, line: &str) {
        // Commands act on this session: its conversation comes back first.
        if self.viewing().is_some() {
            self.focus(None).await;
        }
        let (command, argument) = line
            .split_once(' ')
            .map_or((line, ""), |(c, a)| (c, a.trim()));
        let needs = COMMANDS
            .iter()
            .find(|c| c.name == command)
            .map_or(Needs::Idle, |c| c.needs);
        if needs != Needs::Nothing && self.ready.is_none() {
            self.toast("Still connecting");
            return;
        }
        if needs == Needs::Idle && (self.view.is_busy() || self.rewinding.is_some()) {
            self.toast(format!("Retry {command} when idle"));
            return;
        }
        match command {
            "/exit" | "/quit" => self.request_quit(),
            "/help" => self.show_help(),
            "/sidebar" => self.sidebar = !self.sidebar,
            "/theme" => self.switch_theme(argument),
            "/verbosity" => self.set_verbosity(argument).await,
            "/status" => self.show_status(),
            "/connect" => self.open_connect(),
            "/models" | "/effort" => self.choose_model(command, argument).await,
            "/tasks" => self.open_tasks(),
            "/kill" => self.kill(argument),
            "/trust" => self.trust(argument),
            "/rules" => self.show_rules(),
            "/hooks" => self.show_hooks(),
            "/new" => self.new_session(),
            "/fork" => self.open_fork().await,
            "/rename" => self.open_rename(),
            "/resume" => self.resume_turn().await,
            "/sessions" => self.open_sessions().await,
            "/rewind" => self.open_rewind().await,
            "/mcp" => self.open_mcp(argument),
            "/skills" => self.open_skills(),
            _ => self.run_named(command, argument, line).await,
        }
    }

    /// `/help`: the keys and the commands.
    fn show_help(&mut self) {
        let mut entries: Vec<listing::Entry> = listing::KEYS
            .iter()
            .map(|(key, what)| listing::Entry::new("keys", *key, *what))
            .collect();
        for command in COMMANDS {
            let mut entry = listing::Entry::new("commands", command.usage(), command.about);
            if command.argument.is_empty() {
                entry = entry.run(listing::Act::Command(command.name.to_owned()));
            }
            entries.push(entry);
        }
        let reach = format!("{} keys · {} commands", listing::KEYS.len(), COMMANDS.len());
        self.modal = Some(Modal::Listing(listing::Listing::new(
            "keys", reach, entries,
        )));
    }

    /// `/status`.
    fn show_status(&mut self) {
        let entries = self
            .status()
            .into_iter()
            .map(|(name, value)| listing::Entry::new("status", name, value))
            .collect();
        self.modal = Some(Modal::Listing(listing::Listing::new(
            "status",
            self.model.clone(),
            entries,
        )));
    }

    /// `/connect`, once the running subagents are done.
    fn open_connect(&mut self) {
        if self.children.iter().any(|child| child.finished.is_none()) {
            self.toast("Wait for subagents before reconnecting");
            return;
        }
        if let Some(login) = self.login.take() {
            login.abort();
            self.restore_pending();
        }
        self.modal = Some(Modal::Connect(Dialog::new()));
    }

    /// `/models [model]` and `/effort [level]`: a picker, or the choice made.
    async fn choose_model(&mut self, command: &str, argument: &str) {
        let requested = if command == "/effort" {
            self.model.clone()
        } else {
            qualified(argument)
        };
        if !self.load_models(&requested).await {
            return;
        }
        let Some(ready) = &self.ready else {
            return;
        };
        match (command, argument) {
            ("/models", _) => {
                if argument.is_empty() {
                    self.modal = Some(Modal::Models(ModelPicker::new(
                        &ready.models,
                        &self.model,
                        self.effort,
                    )));
                } else {
                    let model = qualified(argument);
                    if ready.connections.offers(&ready.models, &model) {
                        self.use_model(model, None).await;
                    } else {
                        self.view.notice(
                            Level::Warn,
                            format!(
                                "{model} is not offered by a connected provider ({})",
                                ready.connections.label()
                            ),
                        );
                    }
                }
            }
            ("/effort", "") => {
                self.modal = Some(Modal::Models(ModelPicker::effort(
                    &ready.models,
                    &self.model,
                    self.effort,
                )));
            }
            ("/effort", "default") => self.use_model(self.model.clone(), None).await,
            _ => match parse_effort(argument) {
                Ok(effort)
                    if !efforts(&ready.models, &self.model)
                        .iter()
                        .any(|(e, _)| *e == effort) =>
                {
                    self.view.notice(
                        Level::Warn,
                        format!(
                            "{} has no {} effort; /effort lists its levels",
                            self.model,
                            effort_label(Some(effort))
                        ),
                    );
                }
                Ok(effort) => self.use_model(self.model.clone(), Some(effort)).await,
                Err(error) => self.view.notice(Level::Warn, error),
            },
        }
    }

    /// `/kill <id>`.
    fn kill(&mut self, argument: &str) {
        let Some(ready) = &self.ready else {
            return;
        };
        match argument.parse::<u32>() {
            Ok(id) if ready.exec.kill(&ready.id, id) => {
                self.background.remove(&id);
                self.toast(format!("Stopped command {id}"));
            }
            Ok(id) => self.toast(format!("No command {id} · /tasks")),
            Err(_) => self.toast("/kill <id> · /tasks lists commands"),
        }
    }

    /// Shift-Tab: auto mode on or off. For this session, what would ask runs without asking, but for the guards.
    pub(super) fn toggle_auto(&mut self) {
        let Some(ready) = &self.ready else {
            return;
        };
        let on = !ready.auto.on();
        ready.auto.set(on);
    }

    /// `/trust [off]`.
    fn trust(&mut self, argument: &str) {
        let Some(ready) = &self.ready else {
            return;
        };
        const NOTHING: &str = "this workspace allows nothing; nothing to trust";
        const STOPPED: &str = "stopped trusting this workspace: its allow rules no longer apply";
        const USAGE: &str = "/trust applies this workspace's allow rules; /trust off stops";
        let workspace = &ready.workspace_rules;
        let waiting = workspace.needing_trust();
        let result = match argument {
            "" if waiting.is_empty() => Ok(NOTHING.to_owned()),
            "" => workspace
                .trust()
                .and_then(|()| workspace.reapply(&ready.policy))
                .map(|()| format!("trusted this workspace: {} now apply", waiting.join(", "))),
            "off" => workspace
                .untrust()
                .and_then(|()| workspace.reapply(&ready.policy))
                .map(|()| STOPPED.to_owned()),
            _ => Ok(USAGE.to_owned()),
        };
        match result {
            Ok(text) => self.view.notice(Level::Info, text),
            Err(error) => self.view.notice(Level::Warn, format!("{error:#}")),
        }
    }

    /// `/rules`: the rules, rho's defaults, and where rules are kept.
    /// `/hooks`: each hook, what it runs on, how it runs, and its digest.
    fn show_hooks(&mut self) {
        let Some(ready) = &self.ready else {
            return;
        };
        let mut entries: Vec<listing::Entry> = ready
            .hooks
            .iter()
            .map(|h| {
                let mut text = h.command.clone();
                if let Some(matcher) = &h.matcher {
                    text.push_str(&format!(" · for {matcher}"));
                }
                text.push_str(&format!(" · {} · {}", h.runs, &h.digest[..12]));
                listing::Entry::new("hooks", h.event, text)
            })
            .collect();
        entries.push(listing::Entry::new(
            "where",
            "yours",
            format!(
                "[hooks] in {}; never from a workspace",
                ready.config_path.display()
            ),
        ));
        let reach = match ready.hooks.len() {
            0 => "no hooks".to_owned(),
            n => view::counted(n, "hook", "hooks"),
        };
        self.modal = Some(Modal::Listing(listing::Listing::new(
            "hooks", reach, entries,
        )));
    }

    fn show_rules(&mut self) {
        let Some(ready) = &self.ready else {
            return;
        };
        let rules = ready.policy.list();
        let count = rules.len();
        let yours = ready.config_path.display().to_string();
        let mut entries: Vec<listing::Entry> = rules
            .into_iter()
            .map(|entry| {
                let mut text = entry.rule.to_string();
                if let Some(agent) = &entry.agent {
                    text.push_str(&format!(" · {agent}"));
                }
                if let Some(source) = &entry.source {
                    text.push_str(&format!(" · {}", source.replace(&yours, "config.toml")));
                }
                listing::Entry::new("rules", entry.effect.to_string(), text)
            })
            .collect();
        // What asks every time, before any rule but a deny.
        for name in ready.policy.guards() {
            entries.push(listing::Entry::new("guards", "ask", name));
        }
        // What decides the calls no rule does: rho's own defaults, in the order checked.
        for (name, decision) in ready.policy.defaults() {
            let decision = match name.as_deref() {
                Some("auto mode") if !ready.auto.on() => "off".to_owned(),
                _ => decision.to_string(),
            };
            entries.push(listing::Entry::new(
                "defaults",
                decision,
                name.unwrap_or_else(|| "anything else".to_owned()),
            ));
        }
        entries.push(listing::Entry::new(
            "where",
            "yours",
            format!("[rules] in {}", ready.config_path.display()),
        ));
        let trust = match ready.workspace_rules.needing_trust().is_empty() {
            true => "nothing to trust",
            false if ready.workspace_rules.trusted() => "trusted (/trust off to stop)",
            false => "not trusted: allow rules wait for /trust",
        };
        entries.push(listing::Entry::new(
            "where",
            "workspace",
            format!("[rules] in {}: {trust}", crate::paths::PROJECT_CONFIG),
        ));
        entries.push(listing::Entry::new(
            "where",
            "yours here",
            format!(
                "[rules] in {}: \"always allow … in this workspace\" writes here",
                crate::paths::LOCAL_CONFIG
            ),
        ));
        let reach = match count {
            0 => "no rules yet".to_owned(),
            n => view::counted(n, "rule", "rules"),
        };
        self.modal = Some(Modal::Listing(listing::Listing::new(
            "rules", reach, entries,
        )));
    }

    /// `/sessions`.
    async fn open_sessions(&mut self) {
        let Some(ready) = &self.ready else {
            return;
        };
        match recent_sessions(ready.store.as_ref()).await {
            Err(error) => self
                .view
                .notice(Level::Error, format!("Could not list sessions: {error}")),
            Ok(sessions) => {
                self.sessions = sessions;
                if self.sessions.is_empty() {
                    self.toast("No sessions in this directory yet");
                } else {
                    self.modal = Some(Modal::Sessions(Default::default()));
                }
            }
        }
    }

    /// `/rewind`.
    async fn open_rewind(&mut self) {
        let Some(ready) = &self.ready else {
            return;
        };
        match rewind_points(&ready.session()).await {
            Err(error) => self
                .view
                .notice(Level::Error, format!("could not read the session: {error}")),
            Ok(points) if points.is_empty() && self.undo.is_none() => {
                self.toast("Nothing to rewind")
            }
            Ok(points) => {
                self.modal = Some(Modal::Rewind(Rewind::new(points).undo(self.undo.is_some())))
            }
        }
    }

    /// `/fork`.
    async fn open_fork(&mut self) {
        let Some(ready) = &self.ready else {
            return;
        };
        match super::messages::points(&ready.session()).await {
            Err(error) => self
                .view
                .notice(Level::Error, format!("could not read the session: {error}")),
            Ok(points) if points.is_empty() => self.toast("Nothing to fork"),
            Ok(points) => self.modal = Some(Modal::Fork(MessagePicker::new(points))),
        }
    }

    /// `/mcp`.
    fn open_mcp(&mut self, argument: &str) {
        if !argument.is_empty() {
            return self.view.notice(
                Level::Info,
                "/mcp takes no arguments; MCP approvals are rules now: /rules lists them",
            );
        }
        let Some(ready) = &self.ready else {
            return;
        };
        if ready.servers.is_empty() {
            let config = ready.config_path.display();
            self.view.notice(
                Level::Info,
                format!(
                    "no MCP servers yet: rho mcp add <name> --url <url>, or rho mcp add <name> -- <command>; \
                     they are kept under [mcp] in {config}"
                ),
            );
        } else {
            self.modal = Some(Modal::Mcp(McpPicker::default()));
        }
    }

    /// `/skills`.
    fn open_skills(&mut self) {
        let Some(ready) = &self.ready else {
            return;
        };
        if ready.skills.is_empty() {
            self.view.notice(
                Level::Info,
                "no skills; add .agents/skills/<name>/SKILL.md in this workspace \
                 or ~/.agents/skills/<name>/SKILL.md to share it across workspaces",
            );
        } else {
            self.modal = Some(Modal::Skills(SkillsPicker::new(
                &ready.skills,
                &ready.project_skills,
                &ready.disabled_skills,
            )));
        }
    }

    /// `/skill:name request` starts a skill; `/name task` hands a task to a subagent; anything else is unknown.
    async fn run_named(&mut self, command: &str, argument: &str, line: &str) {
        let Some(ready) = &self.ready else {
            return;
        };
        if let Some(name) = command.strip_prefix("/skill:") {
            let known = ready.skills.for_user().any(|s| s.name == name);
            if known && !self.can_send() {
                self.restore_unsent(line.to_owned());
                return;
            }
            return match known {
                true => self.start_skill(name, argument, line).await,
                false => self.toast(format!("No skill {name} · /skills")),
            };
        }
        let agent = command.strip_prefix('/').filter(|name| {
            !is_command(command) && ready.subagents.list().iter().any(|s| s.name() == *name)
        });
        if let Some(agent) = agent {
            if !argument.is_empty() && !self.can_send() {
                self.restore_unsent(line.to_owned());
                return;
            }
            if !argument.is_empty() {
                self.pin().await;
            }
            return match argument {
                "" => self.toast(format!("/{agent} <task>")),
                task => self.delegate(agent, task, line),
            };
        }
        self.toast(format!("Unknown command {command} · /help"));
    }
}
