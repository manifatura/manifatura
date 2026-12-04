//! The agent: the ChatGPT sign-in, the sandboxed env, the tools, the prompt, the approval policy and the
//! session.
//!
//! Every command runs in the sandbox without asking; the model asks to leave it (`sandbox_permissions:
//! require_escalated`), and that, typing into a command outside it, and MCP tools ask through the agent's
//! `Approvals`, unless a rule allows them. Reads, patches inside the workspace, plans and skills never ask.
//! In auto mode (`/auto`, for the session) those run without asking too. In either mode the guards
//! ([`guards`]) ask, whatever the rules allow.

mod guards;
mod model_choice;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::provider::{Connection, Model, Router, qualified};
use anyhow::{Context, Result, bail};
use manifatura::kit::context::{ContextFile, ContextFiles, SystemPrompt};
use manifatura::kit::{self, Approvals, Summarizer};
use manifatura::policy::{Decision, Entry, Policy, Rule, Rules};
use manifatura::sandbox::Sandbox;
use manifatura::skills::{AGENTS_DIR, SKILL_TOOL, SkillSet, Skills, SystemPromptExt, Visibility};
use manifatura::snapshots::Snapshots;
use manifatura::store::JsonlStore;
use manifatura::subagents::{Definition, Progress, Subagent, Subagents};
use manifatura::tools::Local;
use manifatura::tools::exec::{Exec, is_escalation};
use manifatura::{
    Agent, Effort, Env, Message, Runtime, Session, SessionId, SessionMeta, Store, Tool,
};

use crate::paths;

pub(crate) use self::model_choice::{
    default_effort, effort_label, efforts, fit_effort, parse_effort, recorded_choice,
};

/// Who the agent is and how it works. The tools' guidelines, the `AGENTS.md` files, the directory and the date
/// follow it.
pub(crate) const BASE: &str = include_str!("system.md");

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

/// The name rho signs in as, and keeps its sessions under.
pub(crate) const AGENT_NAME: &str = "rho";

/// Tools that never ask: reading, patching inside the workspace (the sandbox refuses the rest), commands in the
/// sandbox, plans and skills.
const ALLOWED: &[&str] = &[
    "read",
    "grep",
    "glob",
    "apply_patch",
    "exec_command",
    "write_stdin",
    "update_plan",
    "skill",
    "find_tools",
    "task",
];

/// Where a project keeps subagents of its own, beside yours in rho's config directory.
pub(crate) const PROJECT_AGENTS: &str = ".rho/agents";

/// What every subagent you define is told before its own instructions.
const AGENT_PREAMBLE: &str = include_str!("agent/preamble.md");

/// What the screen and the command line ask for.
#[derive(Clone, Debug)]
pub(crate) struct ChatOptions {
    /// Open the most recent session for this directory.
    pub(crate) resume_latest: bool,
    /// Open this session.
    pub(crate) resume: Option<String>,
    /// The model chosen for this run (`--model`), which the session then keeps.
    pub(crate) model: Option<String>,
    /// The effort chosen for this run (`--effort`), which the session then keeps.
    pub(crate) effort: Option<Effort>,
    /// For a session that has not chosen: the config's model (else the plan's first) and effort (else the
    /// model's own default).
    pub(crate) default_model: Option<String>,
    pub(crate) default_effort: Option<Effort>,
    /// Keep the log, behind a button on the screen.
    pub(crate) logs: bool,
    /// Take the mouse for clicks, which also takes the scroll wheel from the terminal.
    pub(crate) mouse: bool,
    /// Your themes, to switch between with `/theme`, and whether the sidebar starts open.
    pub(crate) themes: crate::ui::theme::Themes,
    pub(crate) sidebar: bool,
    /// How much of each call the scrollback shows.
    pub(crate) verbosity: crate::ui::Verbosity,
    /// The context window compaction measures against, instead of the model's own.
    pub(crate) context_window: Option<u32>,
    /// Your rules and skill directories from `config.toml`.
    pub(crate) rules: Rules,
    pub(crate) compat: Vec<paths::Compat>,
    pub(crate) skill_dirs: Vec<PathBuf>,
    /// What starting up changed, such as old config files folded into `config.toml`, for the screen.
    pub(crate) notices: Vec<String>,
}

/// The agent and its session, set up once rho is connected.
pub(crate) struct Prepared {
    pub(crate) runtime: Runtime,
    pub(crate) agent: Agent,
    pub(crate) id: SessionId,
    session: Option<Session>,
    /// The session's conversation so far, when it was resumed.
    pub(crate) history: Vec<Message>,
    /// Its records, for what the transcript shows beside the conversation.
    pub(crate) entries: Vec<manifatura::Entry>,
    pub(crate) store: Arc<JsonlStore>,
    /// The instruction files the prompt includes.
    pub(crate) files: Vec<PathBuf>,
    /// The context files as loaded, and the directory, for building the prompt again.
    pub(crate) context: Vec<ContextFile>,
    pub(crate) cwd: PathBuf,
    /// The skills the prompt lists, which `/skill:name` also starts.
    pub(crate) skills: SkillSet,
    pub(crate) project_skills: BTreeMap<String, Visibility>,
    pub(crate) disabled_skills: BTreeSet<String>,
    pub(crate) skill_overrides: paths::WorkspaceOverrides,
    live_skills: LiveSkills,
    /// The session whose turn last failed for want of room, even after a summary.
    pub(crate) overflowed: Overflowed,
    /// The subagents behind the `task` tool, which `/name task` also starts.
    pub(crate) subagents: Subagents,
    /// What the running subagents do, event by event, for the screen to follow them.
    pub(crate) progress: Option<tokio::sync::mpsc::UnboundedReceiver<Progress>>,
    /// The files as each turn found them, for `/rewind`.
    pub(crate) snapshots: Snapshots,
    /// Where the tools act.
    pub(crate) env: Arc<Sandbox<Local>>,
    /// The sandbox, described.
    pub(crate) sandbox: String,
    /// The MCP servers in the config, and where each stands.
    pub(crate) servers: Vec<crate::mcp::Server>,
    pub(crate) mcp_connections: crate::mcp::Connections,
    /// What went wrong along the way, to show.
    pub(crate) problems: Vec<String>,
    pub(crate) approvals: Approvals,
    pub(crate) exec: Exec,
    pub(crate) policy: Policy,
    /// Whether the session on screen runs in auto mode.
    pub(crate) auto: AutoMode,
    /// The workspace's rule files, and whether you trust what they grant.
    pub(crate) workspace_rules: crate::trust::WorkspaceRules,
    /// Your `config.toml`, where "always allow … everywhere" writes.
    pub(crate) config_path: PathBuf,
    /// The models the plan offers, and the one in use.
    pub(crate) models: Vec<Model>,
    pub(crate) model: String,
    pub(crate) effort: Option<Effort>,
    pub(crate) connection: Connection,
    pub(crate) router: Router,
    /// What the prompt starts with, read again for each new session.
    pub(crate) base: Base,
}

impl Prepared {
    /// A local command can use a temporary handle during startup. Only the subscription
    /// retains the actor for conversation turns, once its tool set is complete.
    pub(crate) fn session(&self) -> Session {
        self.session
            .clone()
            .unwrap_or_else(|| self.runtime.session(&self.agent, self.id.clone()))
    }

    pub(crate) fn subscribe(&mut self) -> tokio::sync::broadcast::Receiver<manifatura::Event> {
        self.session
            .get_or_insert_with(|| self.runtime.session(&self.agent, self.id.clone()))
            .subscribe()
    }

    pub(crate) fn select(&mut self, id: SessionId) {
        if self.id != id {
            self.session.take();
            self.id = id;
            // Auto mode is the session's: another one starts asking again.
            self.auto.set(false);
        }
    }
}

/// Auto mode: what would ask runs without asking, but for the guards and your own `ask` rules. It holds for the session on screen and its subagents, and for no other: it is never saved, and
/// opening or starting a session turns it off. Clones share it.
#[derive(Clone, Debug, Default)]
pub(crate) struct AutoMode(Arc<std::sync::atomic::AtomicBool>);

impl AutoMode {
    pub(crate) fn on(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set(&self, on: bool) {
        self.0.store(on, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Builds the agent: its env, tools, instructions and hooks, the runtime, and the session to open.
pub(crate) async fn prepare(
    cwd: PathBuf,
    store: Arc<JsonlStore>,
    options: ChatOptions,
    mcp: Vec<(String, crate::mcp::Entry)>,
    connection: Result<Connection>,
) -> Result<Prepared> {
    let mut problems = options.notices.clone();
    let connection = connection.unwrap_or_else(|error| {
        problems.push(format!("could not read the provider connection: {error}"));
        Connection::Disconnected
    });
    // Servers whose every call asks, whatever the rules allow.
    let always_ask: Vec<String> = mcp
        .iter()
        .filter(|(_, entry)| entry.config.approve)
        .map(|(name, _)| name.clone())
        .collect();
    let servers: Vec<_> = mcp
        .into_iter()
        .map(|(name, entry)| crate::mcp::Server::new(name, entry))
        .collect();
    // The session to open, and what it last chose: a session keeps its model and effort, whatever the defaults
    // are now, until one is chosen for it (a flag, /model, /effort).
    let known = recent_sessions(store.as_ref()).await?;
    let id = match (&options.resume, options.resume_latest) {
        (Some(id), _) => {
            let id = SessionId::from(id.as_str());
            if !known.iter().any(|s| s.id == id) {
                bail!(
                    "no session {} in this directory; `rho --resume` lists them",
                    id.as_str()
                );
            }
            id
        }
        (_, true) => known
            .iter()
            .max_by_key(|s| s.updated)
            .map_or_else(SessionId::new, |latest| latest.id.clone()),
        _ => SessionId::new(),
    };
    // A new session is only written once it is used, so starting rho and quitting leaves nothing behind.
    let existed = known.iter().any(|s| s.id == id);
    let entries = if existed {
        store.load(&id).await?
    } else {
        Vec::new()
    };
    let (recorded_model, recorded_effort) = recorded_choice(&entries);
    let model = options
        .model
        .as_ref()
        .or(recorded_model.as_ref())
        .or(options.default_model.as_ref())
        .map_or_else(String::new, |m| qualified(m));
    let effort = options
        .effort
        .or(recorded_effort)
        .or(options.default_effort);

    let local = Local::new(&cwd)?;
    let env = Arc::new(
        Sandbox::new(local)
            .context("starting the sandbox")?
            .protect(".rho")
            .allow_unsandboxed(true),
    );
    let sandbox = env.describe();
    let exec = Exec::new().escalation(true);
    use manifatura::tools::{glob, grep, read};
    let mut tools = vec![read(), grep(), glob(), crate::tools::apply_patch()];
    tools.extend(exec.tools());
    tools.push(crate::tools::update_plan());
    let (progress, watched) = tokio::sync::mpsc::unbounded_channel();
    let project = paths::project_config(&cwd)?;
    let config_path = paths::config_path();
    let workspace_rules =
        crate::trust::WorkspaceRules::load(&paths::config_dir(), &cwd, project.rules.clone())?;
    let auto = AutoMode::default();
    let policy = policy(
        &options.rules,
        &workspace_rules,
        &always_ask,
        &config_path,
        &cwd,
        &exec,
        &auto,
        &mut problems,
    )?;
    let home = std::env::var_os("HOME");
    let mut files = ContextFiles::new()
        .max_bytes(32 * 1024)
        .user_file(paths::config_dir().join("AGENTS.md"));
    let skills = skill_sources(
        home.as_deref().map(Path::new),
        &paths::config_dir(),
        &options.compat,
        &options.skill_dirs,
    );
    if let Some(home) = &home {
        files = files.home(home);
    }
    let files = files.load(&*env).await;
    let skills = skills.load(&*env).await;
    let skill_overrides = paths::WorkspaceOverrides::skills(&paths::config_dir(), &cwd)?;
    let mut disabled_skills = BTreeSet::new();
    for skill in skills.skills() {
        if skill_overrides.disabled(&skill.name)? {
            disabled_skills.insert(skill.name.clone());
        }
    }
    let skills = skills.with_visibility(effective_visibility(&project.skills, &disabled_skills));
    let live_skills = LiveSkills::default();
    live_skills.update(&skills);
    problems.extend(skills.warnings().iter().cloned());
    let parts = PromptParts {
        files: files.clone(),
        skills: skills.clone(),
        cwd: cwd.clone(),
    };
    // Every tool rho has when a subagent is built: its own, the task tool, and the skill and catalog tools.
    let mut known: Vec<String> = tools.iter().map(|t| t.name().to_owned()).collect();
    known.extend(
        [
            manifatura::subagents::TASK_TOOL,
            SKILL_TOOL,
            kit::SEARCH_TOOL,
            kit::CALL_TOOL,
        ]
        .map(str::to_owned),
    );
    let subagents = subagents(
        &paths::config_dir().join("agents"),
        &cwd.join(PROJECT_AGENTS),
        &policy,
        &parts,
        &known,
        &mut problems,
    )
    .on_event(move |p: &Progress| {
        let _ = progress.send(p.clone());
    });
    if !subagents.list().is_empty() {
        tools.push(subagents.tool());
    }

    // The UI adds MCP tools as servers connect. Install their catalog even if all are disabled.
    let deferred = tools.iter().any(|tool| tool.is_deferred()) || !servers.is_empty();

    tools.extend(skills.tool());
    let (base, problem) = Base::load(&paths::config_dir());
    problems.extend(problem);
    let instructions = instructions(&base.text, &tools, &files, &skills, &cwd);

    // rho's own repository, outside the workspace: git writes there unsandboxed, which only rho asks for.
    let snapshots = Snapshots::new(paths::snapshots_dir(&cwd)).unsandboxed(true);
    let approvals = Approvals::new();
    let mcp_connections = crate::mcp::Connections::default();
    let summarizer = Arc::new(Summarizer::default());
    let overflowed = Overflowed::default();
    let router = Router::default();
    router.update(&connection, &[]);
    let mut agent = Agent::new(instructions)
        .name(AGENT_NAME)
        .model(model.clone())
        .max_steps(200)
        .tools(tools);
    if let Some(tokens) = options.context_window {
        agent = agent.context_window(tokens);
    }
    if let Some(effort) = effort {
        agent = agent.reasoning(effort);
    }
    // Keep live MCP guidance out of the fixed prompt. The catalog sees the live tool set and
    // unwraps run_tool before the approval hooks see the call.
    // Tools a rule denies as a whole are left out once the MCP tools are in and before the catalog indexes them.
    agent = agent
        .hooks(kit::system_delta())
        .hooks(mcp_connections.hooks())
        .hooks(policy.hide_denied());
    if deferred {
        agent = agent.hooks(kit::catalog());
    }
    let agent = agent
        .hooks(live_skills.hooks())
        // A skill already in the context is not loaded again.
        .hooks(skills.hooks())
        .hooks(policy.hooks(&approvals))
        .hooks(exec.hooks())
        .hooks(snapshots.hooks())
        // Older turns' tool results stay in the session but out of the requests; a summary is asked for only past
        // 85% of the window, or when the provider still finds the request too long.
        .hooks(kit::compaction::drop_old_results())
        .hooks(kit::compaction::auto(0.85, summarizer.clone()))
        .hooks(kit::compaction::on_overflow(summarizer))
        .hooks(overflow_seen(&overflowed));

    let runtime = Runtime::builder()
        .provider(router.clone())
        .store(store.clone())
        .env(env.clone())
        .build();
    let history = manifatura::Entry::history(&entries);
    Ok(Prepared {
        runtime,
        agent,
        id,
        session: None,
        history,
        entries,
        store,
        files: files.iter().map(|file| file.path.clone()).collect(),
        context: files,
        cwd: cwd.clone(),
        skills,
        project_skills: project.skills,
        disabled_skills,
        skill_overrides,
        live_skills,
        overflowed,
        subagents,
        progress: Some(watched),
        snapshots,
        env,
        sandbox,
        servers,
        mcp_connections,
        problems,
        approvals,
        exec,
        policy,
        auto,
        workspace_rules,
        config_path,
        models: Vec::new(),
        model,
        effort,
        connection,
        router,
        base,
    })
}

/// The session whose turn last failed because its context no longer fit the window.
pub(crate) type Overflowed = Arc<std::sync::Mutex<Option<SessionId>>>;

/// After `on_overflow` has had its go: a request still too long marks its session, so the screen can say what to do.
fn overflow_seen(overflowed: &Overflowed) -> manifatura::Hooks {
    let overflowed = overflowed.clone();
    manifatura::Hooks::new().on(move |e: manifatura::hook::ModelError, cx| {
        let overflowed = overflowed.clone();
        async move {
            if e.error.kind == manifatura::ErrorKind::ContextOverflow {
                *overflowed.lock().unwrap() = Some(cx.session_id().clone());
            }
            manifatura::hook::Recover::Fail
        }
    })
}

/// The system prompt: rho's instructions, the tools' guidelines, the context files, the skills the model may
/// load, the directory and the date.
fn instructions(
    base: &str,
    tools: &[Tool],
    files: &[ContextFile],
    skills: &SkillSet,
    cwd: &Path,
) -> String {
    SystemPrompt::new(base)
        .tools(tools)
        .context_files(files)
        .skills(skills)
        .cwd(cwd)
        .date(today())
        .build()
}

fn effective_visibility(
    project: &BTreeMap<String, Visibility>,
    disabled: &BTreeSet<String>,
) -> BTreeMap<String, Visibility> {
    let mut visibility = project.clone();
    visibility.extend(disabled.iter().cloned().map(|name| (name, Visibility::Off)));
    visibility
}

/// Sessions share this gate even if their catalog and tool schema were built earlier.
#[derive(Clone, Default)]
struct LiveSkills(Arc<Mutex<BTreeSet<String>>>);

impl LiveSkills {
    fn update(&self, skills: &SkillSet) {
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

    fn hooks(&self) -> manifatura::Hooks {
        use manifatura::hook::{Decision, ToolCall};
        let live = self.clone();
        manifatura::Hooks::new().on(move |event: ToolCall, _| {
            let blocked = event.call.name == SKILL_TOOL
                && !event
                    .call
                    .input
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| live.0.lock().unwrap().contains(name));
            async move {
                if blocked {
                    Decision::Deny(
                        "This skill is not available to the model in this workspace.".into(),
                    )
                } else {
                    Decision::Run(event)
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
            &self.cwd,
        );
    }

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
            &self.cwd,
        );
        self.agent = self.agent.clone().with_instructions(text);
        (problem, Some(&self.base))
    }
}

/// Update the catalog and skill tool used by new sessions.
fn with_skills(
    agent: Agent,
    base: &str,
    files: &[ContextFile],
    skills: &SkillSet,
    cwd: &Path,
) -> Agent {
    let agent = match skills.tool() {
        Some(tool) => agent.with_tool(tool),
        None => agent.without_tool(manifatura::skills::SKILL_TOOL),
    };
    let text = instructions(base, agent.tool_list(), files, skills, cwd);
    agent.with_instructions(text)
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

/// Later sources override earlier ones: shared skills, configured directories, rho's own, then project skills.
fn skill_sources(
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

/// What a subagent's own prompt holds besides its body and its tools' guidelines.
#[derive(Clone)]
pub(crate) struct PromptParts {
    /// The context files (`AGENTS.md`), for a definition with `agents_md`.
    pub(crate) files: Vec<ContextFile>,
    /// The skills, for a subagent with the skill tool.
    pub(crate) skills: SkillSet,
    pub(crate) cwd: PathBuf,
}

/// A defined subagent's own agent, built from its parent's when its task starts: only the tools its `tools` name,
/// and a prompt of its own: rho's subagent preamble and its body, the
/// guidelines of the tools it has, `AGENTS.md` unless it says not to, the skills when it can load them, and where
/// and when it runs. The hooks are its parent's.
fn subagent_agent(parent: Agent, definition: &Definition, parts: &PromptParts) -> Agent {
    let agent = manifatura::subagents::keep_tools(parent, definition.tools.as_deref());
    let tools = agent.tool_list().to_vec();
    let body = format!("{AGENT_PREAMBLE}\n\n{}", definition.body.trim());
    let mut prompt = SystemPrompt::new(body).tools(&tools);
    if definition.agents_md {
        prompt = prompt.context_files(&parts.files);
    }
    if tools.iter().any(|t| t.name() == SKILL_TOOL) {
        prompt = prompt.skills(&parts.skills);
    }
    agent.with_instructions(prompt.cwd(&parts.cwd).date(today()).build())
}

/// A project definition replaces the entire personal definition of the same name, its rules included. A
/// definition's `rules` apply to that agent and may only ask and deny: what an agent may do is yours to grant.
/// A defined subagent is an agent of its own ([`subagent_agent`]); one with `fork` runs the session's agent, with
/// its body before the task. A `tools` name that is no tool rho has is a problem, as a likely typo.
fn subagents(
    personal: &Path,
    project: &Path,
    policy: &Policy,
    parts: &PromptParts,
    known: &[String],
    problems: &mut Vec<String>,
) -> Subagents {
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
        let subagent = match definition.fork {
            true => {
                let mut definition = definition;
                definition.body = format!("{AGENT_PREAMBLE}\n\n{}", definition.body.trim());
                Subagent::from_definition(definition)
            }
            false => {
                let (definition, parts) = (definition.clone(), parts.clone());
                Subagent::from_definition(definition.clone())
                    .shape(move |parent| Ok(subagent_agent(parent, &definition, &parts)))
            }
        };
        list.push(subagent);
    }
    Subagents::new(list)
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
    let grants = rules.grants();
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
            Ok(definition) => found.push((path, definition)),
            Err(error) => problems.push(format!("{}: {error}; left out", path.display())),
        }
    }
    found
}

/// Where "always allow" may keep a rule: the first is the workspace's `.rho/config.local.toml`,
/// the second your `config.toml`.
pub(crate) const REMEMBER_HERE: &str = "in this workspace";
pub(crate) const REMEMBER_EVERYWHERE: &str = "everywhere";

/// What asks and what may run: rho's guards, your rules, the workspace's (whose grants wait for trust, and which
/// never let a command out of the sandbox), then rho's defaults, which auto mode turns to allow.
#[allow(clippy::too_many_arguments)]
fn policy(
    user: &Rules,
    workspace: &crate::trust::WorkspaceRules,
    always_ask: &[String],
    config_path: &Path,
    cwd: &Path,
    exec: &Exec,
    auto: &AutoMode,
    problems: &mut Vec<String>,
) -> Result<Policy> {
    let user_source = config_path.display().to_string();
    let policy = Policy::new()
        .rules(&user_source, user)
        .map_err(|e| anyhow::anyhow!("[rules] in {user_source}: {e}"))?;
    let mut policy = workspace.apply(policy)?;
    for server in always_ask {
        let rule = Rule::tool(format!("mcp__{server}__*"));
        let source = format!("{user_source} ([mcp.{server}] approve = true)");
        policy = policy.entry(Entry::new(rule, Decision::Ask).source(source));
    }
    let waiting = workspace.needing_trust();
    if !waiting.is_empty() && !workspace.trusted() {
        problems.push(format!(
            "this workspace allows {}; type /trust to apply these rules",
            waiting.join(", "),
        ));
    }
    let typing = exec.clone();
    let auto = auto.clone();
    let mut policy = guards::guards(policy)
        .when_named("auto mode", move |_, _| auto.on(), Decision::Allow)
        .when_named(
            "leaving the sandbox",
            |call, _| is_escalation(call),
            Decision::Ask,
        )
        .when_named(
            "typing into a command outside the sandbox",
            move |call, cx| typing.types_into_escalated(call, cx.session),
            Decision::Ask,
        );
    for tool in ALLOWED {
        policy = policy.tool_default(*tool, Decision::Allow);
    }
    // A session and its subagents share their "always" answers.
    let policy = policy.session_tree(manifatura::subagents::root);
    let (everywhere, here) = (config_path.to_path_buf(), cwd.join(paths::LOCAL_CONFIG));
    Ok(policy
        .default(Decision::Ask)
        // A workspace file cannot let a command out of the sandbox, so such a call offers only your config.toml.
        .remember_in(REMEMBER_HERE, paths::LOCAL_CONFIG)
        .remember_in(REMEMBER_EVERYWHERE, user_source.clone())
        // An MCP tool's approval may be kept as a rule for the tool, whatever its arguments.
        .remember_tools(|_, cx| cx.alias.is_some_and(|a| a.starts_with("mcp__")))
        .on_remember(move |rule, place| {
            let path = match place {
                Some(REMEMBER_EVERYWHERE) => &everywhere,
                _ => &here,
            };
            if let Err(error) = paths::remember(path, rule) {
                tracing::warn!("could not save the rule {rule}: {error:#}");
            }
        }))
}

/// The model Codex names sessions with on the plan.
const TITLE_MODEL: &str = "openai/gpt-5.6-luna";

/// What names a session: Codex's model at low effort when the plan has it, else the session's own model and
/// effort.
pub(crate) fn titler(models: &[Model], model: &str, effort: Option<Effort>) -> kit::Titler {
    match models.iter().any(|m| m.slug == TITLE_MODEL) {
        true => kit::Titler::new().model(TITLE_MODEL).effort(Effort::Low),
        false => {
            let titler = kit::Titler::new().model(model);
            match effort {
                Some(effort) => titler.effort(effort),
                None => titler,
            }
        }
    }
}

/// This directory's sessions, most recent first.
pub(crate) async fn recent_sessions(store: &dyn Store) -> Result<Vec<SessionMeta>> {
    let mut sessions = store.list().await?;
    sessions.retain(|s| s.agent.as_deref() == Some(AGENT_NAME));
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated));
    Ok(sessions)
}

/// How long ago a time in milliseconds since the epoch was, roughly.
pub(crate) fn ago(ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let minutes = now.saturating_sub(ms) / 60_000;
    match minutes {
        0 => "just now".into(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        _ => format!("{} days ago", minutes / 1440),
    }
}

/// Today's local date, for the system prompt. Day granularity keeps the prompt the same all day, so the
/// provider's prompt cache stays warm.
fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {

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
        let prompt = instructions(&base.text, &[], &[], &SkillSet::default(), &dir);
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

    use super::*;
    use manifatura::ToolCall;
    use serde_json::json;

    fn call(name: &str, input: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        }
    }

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
        let agent = Agent::new("test").tools(skills.tool()).hooks(live.hooks());
        let provider = ScriptedProvider::new()
            .call(SKILL_TOOL, json!({"name": name}))
            .text("done")
            .call(SKILL_TOOL, json!({"name": name}))
            .text("done");
        let runtime = Runtime::builder().provider(provider.clone()).build();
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
    fn remote(server: &str, name: &str) -> Tool {
        Tool::new(format!("{server}__{name}"), "A remote tool.")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("ok") })
            .with_remote_origin(server, name)
    }

    #[test]
    fn with_subagents_the_prompt_says_to_keep_what_their_reports_found() {
        let cwd = PathBuf::from("/w");
        let tools = vec![manifatura::tools::read()];
        let without = instructions(BASE, &tools, &[], &SkillSet::default(), &cwd);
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
        with.push(Subagents::new([Subagent::from_definition(def)]).tool());
        let prompt = instructions(BASE, &with, &[], &SkillSet::default(), &cwd);
        assert!(
            prompt.contains("a table of what was affected")
                && prompt.contains("\"several services\""),
            "{prompt}"
        );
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

    #[tokio::test(flavor = "multi_thread")]
    async fn an_mcp_tool_remembered_in_a_session_runs_in_its_subagents_without_asking() {
        use manifatura::kit::{Answer, ApprovalEvent};
        use manifatura::{Content, testing::ScriptedProvider};
        let dir = std::env::temp_dir().join(manifatura::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let workspace = crate::trust::WorkspaceRules::load(&dir, &dir, Rules::default()).unwrap();
        let user = Rules {
            deny: vec!["mcp__exa__delete".into()],
            ..Rules::default()
        };
        let mut problems = Vec::new();
        let policy = policy(
            &user,
            &workspace,
            &[],
            &dir.join("config.toml"),
            &dir,
            &Exec::new(),
            &AutoMode::default(),
            &mut problems,
        )
        .unwrap();
        let reviewer =
            Definition::parse("---\nname: reviewer\ndescription: Inspect\n---\n").unwrap();
        let subs = Subagents::new([Subagent::from_definition(reviewer)]);
        let crawl = Tool::new("exa__crawl", "Crawls.")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("crawled") })
            .with_remote_origin("exa", "crawl");
        let approvals = Approvals::new();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (a, seen, mut events) = (approvals.clone(), asked.clone(), approvals.subscribe());
        tokio::spawn(async move {
            while let Ok(ApprovalEvent::Requested(r)) = events.recv().await {
                seen.lock().unwrap().push(r.clone());
                a.answer(&r.id, Answer::AllowAndRememberIn(REMEMBER_HERE.into()));
            }
        });
        let provider = ScriptedProvider::new()
            .call("exa__crawl", json!({}))
            .call("task", json!({"agent": "reviewer", "prompt": "crawl"}))
            .call("exa__crawl", json!({}))
            .call("exa__crawl", json!({}))
            .text("crawled twice")
            .text("done");
        let delete = Tool::new("exa__delete", "Deletes.")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("deleted") })
            .with_remote_origin("exa", "delete");
        let agent = Agent::new("test")
            .name(AGENT_NAME)
            .tool(&crawl)
            .tool(&delete)
            .tool(subs.tool())
            .hooks(policy.hide_denied())
            .hooks(policy.hooks(&approvals));
        let rt = Runtime::builder().provider(provider.clone()).build();
        rt.session(&agent, SessionId::new())
            .prompt("Go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let child: Vec<_> = provider.requests()[4]
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                Content::ToolResult { output, .. } => Some(output.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(child, ["crawled", "crawled"], "{child:?}");
        assert!(
            provider
                .requests()
                .iter()
                .all(|r| r.tools.iter().all(|t| t.name != "exa__delete")),
            "a tool denied as a whole is offered to neither"
        );
        let asked = asked.lock().unwrap();
        assert_eq!(
            asked.len(),
            1,
            "the main agent asks once; the child is allowed"
        );
        assert_eq!(asked[0].agent.as_deref(), Some(AGENT_NAME));
        assert_eq!(asked[0].remember.as_deref(), Some("mcp__exa__crawl"));
        let local = std::fs::read_to_string(dir.join(paths::LOCAL_CONFIG)).unwrap();
        assert!(local.contains("allow = [\"mcp__exa__crawl\"]"), "{local}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_policy_asks_only_to_leave_the_sandbox_and_for_other_tools() {
        let dir = std::env::temp_dir().join(format!("rho-policy-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".rho")).unwrap();
        let project = Rules {
            allow: vec!["exec_command(curl)".into()],
            deny: vec!["exec_command(git push)".into()],
            ..Rules::default()
        };
        let mut problems = Vec::new();
        let workspace = crate::trust::WorkspaceRules::load(&dir, &dir, project).unwrap();
        let user = Rules {
            allow: vec!["mcp__bank__*".into()],
            ..Rules::default()
        };
        let policy = policy(
            &user,
            &workspace,
            &["bank".to_string()],
            &dir.join("config.toml"),
            &dir,
            &Exec::new(),
            &AutoMode::default(),
            &mut problems,
        )
        .unwrap();
        let s = SessionId::from("s");
        let mcp = |name: &str, alias: &str| {
            policy.decide(
                &call(name, json!({})),
                manifatura::policy::Context::new(&s).alias(alias),
            )
        };
        let pay = mcp("bank__pay", "mcp__bank__pay");
        assert_eq!(
            pay.decision,
            Decision::Ask,
            "approve = true asks over an allow"
        );
        assert!(pay.remember.is_empty(), "and offers nothing to remember");
        let issue = mcp("github__create_issue", "mcp__github__create_issue");
        assert_eq!(issue.decision, Decision::Ask);
        assert_eq!(issue.remember, [Rule::tool("mcp__github__create_issue")]);
        let decide = |c: &ToolCall| {
            policy
                .decide(c, manifatura::policy::Context::new(&s))
                .decision
        };
        assert_eq!(
            decide(&call("exec_command", json!({"cmd": "npm install"}))),
            Decision::Allow,
            "sandboxed"
        );
        let escalated = json!({"cmd": "npm install", "sandbox_permissions": "require_escalated", "justification": "x"});
        assert_eq!(decide(&call("exec_command", escalated)), Decision::Ask);
        assert_eq!(
            decide(&call("apply_patch", json!({"input": "…"}))),
            Decision::Allow
        );
        assert_eq!(
            decide(&call("mcp__github__create_issue", json!({}))),
            Decision::Ask
        );
        assert_eq!(
            decide(&call("exec_command", json!({"cmd": "git push"}))),
            Decision::Deny,
            "the project denies"
        );
        let curl = json!({"cmd": "curl x", "sandbox_permissions": "require_escalated"});
        assert_eq!(
            decide(&call("exec_command", curl)),
            Decision::Ask,
            "the project cannot allow"
        );
        assert!(problems[0].contains("type /trust"), "{problems:?}");
        workspace.trust().unwrap();
        workspace.reapply(&policy).unwrap();
        let curl = json!({"cmd": "curl x", "sandbox_permissions": "require_escalated"});
        assert_eq!(
            decide(&call("exec_command", curl)),
            Decision::Ask,
            "trusted, the project still cannot let a command out of the sandbox"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn leaving_the_sandbox_can_be_remembered_only_in_your_config() {
        use manifatura::kit::{Answer, ApprovalEvent};
        use manifatura::testing::ScriptedProvider;
        let dir = std::env::temp_dir().join(manifatura::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let workspace = crate::trust::WorkspaceRules::load(&dir, &dir, Rules::default()).unwrap();
        let mut problems = Vec::new();
        let config = dir.join("config.toml");
        let policy = policy(
            &Rules::default(),
            &workspace,
            &[],
            &config,
            &dir,
            &Exec::new(),
            &AutoMode::default(),
            &mut problems,
        )
        .unwrap();
        let approvals = Approvals::new();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (a, seen, mut events) = (approvals.clone(), asked.clone(), approvals.subscribe());
        tokio::spawn(async move {
            while let Ok(ApprovalEvent::Requested(r)) = events.recv().await {
                seen.lock().unwrap().push(r.places.clone());
                a.answer(&r.id, Answer::AllowAndRemember);
            }
        });
        let tool = Tool::new("exec_command", "Runs a command.")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("ran") });
        let provider = ScriptedProvider::new()
            .call(
                "exec_command",
                json!({"cmd": "az account show", "sandbox_permissions": "require_escalated", "justification": "x"}),
            )
            .call("exec_command", json!({"cmd": "npm install left-pad"}))
            .text("done");
        let agent = Agent::new("test")
            .name(AGENT_NAME)
            .tool(&tool)
            .hooks(policy.hooks(&approvals));
        let rt = Runtime::builder().provider(provider).build();
        rt.session(&agent, SessionId::new())
            .prompt("Go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let asked = asked.lock().unwrap();
        assert_eq!(
            asked[0],
            [REMEMBER_EVERYWHERE],
            "only your config.toml can allow it"
        );
        let mine = std::fs::read_to_string(&config).unwrap();
        assert!(mine.contains("exec_command(az)"), "{mine}");
        let local = std::fs::read_to_string(dir.join(paths::LOCAL_CONFIG)).unwrap_or_default();
        assert!(!local.contains("exec_command(az)"), "{local}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn auto_mode_allows_what_would_ask_but_the_guards_still_ask() {
        let dir = std::env::temp_dir().join(manifatura::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let workspace = crate::trust::WorkspaceRules::load(&dir, &dir, Rules::default()).unwrap();
        let user = Rules {
            allow: vec!["exec_command(rm)".into()],
            ..Rules::default()
        };
        let auto = AutoMode::default();
        let policy = policy(
            &user,
            &workspace,
            &[],
            &dir.join("config.toml"),
            &dir,
            &Exec::new(),
            &auto,
            &mut Vec::new(),
        )
        .unwrap();
        let s = SessionId::from("s");
        let decide = |c: &ToolCall| {
            let mut cx = manifatura::policy::Context::new(&s);
            if let Some(tool) = c.name.strip_prefix("mcp:") {
                cx = cx.alias(tool);
            }
            policy.decide(c, cx)
        };
        let out = |line: &str| {
            call(
                "exec_command",
                json!({"cmd": line, "sandbox_permissions": "require_escalated"}),
            )
        };
        let inside = |line: &str| call("exec_command", json!({ "cmd": line }));
        let search = call("mcp:mcp__exa__search", json!({}));
        let delete = call("mcp:mcp__github__delete_repo", json!({}));

        for on in [false, true] {
            auto.set(on);
            // The same guards in either mode, inside the sandbox too, before your allow rule for `rm`.
            for c in [
                inside("rm -rf build"),
                out("git push --force"),
                delete.clone(),
            ] {
                let v = decide(&c);
                assert_eq!(v.decision, Decision::Ask, "{c:?}");
                assert!(v.guard.is_some(), "{c:?}");
            }
            assert_eq!(decide(&inside("cargo test")).decision, Decision::Allow);
        }
        // What auto mode changes: what would ask, leaving the sandbox or calling a tool.
        for c in [out("npm install"), out("./deploy.sh"), search.clone()] {
            auto.set(false);
            assert_eq!(decide(&c).decision, Decision::Ask, "{c:?}");
            auto.set(true);
            assert_eq!(decide(&c).decision, Decision::Allow, "{c:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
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

    fn model(slug: &str, default: Option<Effort>, efforts: &[Effort]) -> Model {
        let mut m = Model::new(slug);
        m.default_effort = default;
        m.efforts = efforts.iter().map(|e| (*e, String::new())).collect();
        m
    }

    #[test]
    fn an_effort_the_model_lacks_falls_through_to_the_next_then_its_default() {
        let models = [
            model("a", Some(Effort::Medium), &[Effort::Low, Effort::Medium]),
            model("b", Some(Effort::High), &[Effort::High, Effort::XHigh]),
        ];
        let fit = |model, wanted: &[Option<Effort>]| fit_effort(&models, model, wanted);
        // A flag, then what the session recorded, then the config's default.
        assert_eq!(
            fit("a", &[Some(Effort::Low), Some(Effort::Medium)]),
            Some(Effort::Low)
        );
        assert_eq!(
            fit("a", &[None, Some(Effort::XHigh), Some(Effort::Low)]),
            Some(Effort::Low)
        );
        assert_eq!(fit("b", &[Some(Effort::Low), None]), Some(Effort::High));
        assert_eq!(fit("b", &[]), Some(Effort::High));
        // A model the catalog does not know takes what is asked.
        assert_eq!(fit("c", &[Some(Effort::Max)]), Some(Effort::Max));
        assert_eq!(default_effort(&models, "c"), None);
    }

    #[test]
    fn the_last_choice_recorded_is_the_sessions() {
        let change = |model: Option<&str>, reasoning| {
            manifatura::Entry::new(
                None,
                manifatura::Record::ModelChange {
                    model: model.map(str::to_string),
                    reasoning,
                },
            )
        };
        let entries = [
            change(Some("a"), Some(Effort::Low)),
            change(Some("b"), None),
            change(None, Some(Effort::High)),
        ];
        assert_eq!(
            recorded_choice(&entries),
            (Some("b".to_string()), Some(Effort::High))
        );
        assert_eq!(recorded_choice(&[]), (None, None));
    }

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

    #[test]
    fn efforts_read_and_print() {
        assert_eq!(parse_effort("High"), Ok(Effort::High));
        assert_eq!(parse_effort("none"), Ok(Effort::Off));
        assert_eq!(parse_effort("xhigh"), Ok(Effort::XHigh));
        assert!(parse_effort("extreme").is_err());
        assert_eq!(effort_label(None), "default");
        assert_eq!(effort_label(Some(Effort::Medium)), "medium");
    }
}
