//! The agent: the ChatGPT sign-in, the sandboxed env, the tools, the prompt, the approval policy and the
//! session.
//!
//! Every command runs in the sandbox without asking; the model asks to leave it (`sandbox_permissions:
//! require_escalated`), and that, typing into a command outside it, and MCP tools ask through the agent's
//! `Approvals`, unless a rule allows them. Reads, patches inside the workspace, plans and skills never ask.
//! In auto mode (Shift-Tab, for the session) those run without asking too. In either mode the guards
//! ([`guards`]) ask, whatever the rules allow.

mod failures;
mod guards;
pub(crate) mod media;
mod model_choice;
mod policy;
mod prompt;
mod sessions;
mod skills;
mod subagents;
mod tools;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use manifatura::actions::{Actions, Approvals};
use manifatura::durable::{Durable, Resume, Resuming, Storage};
use manifatura::kit::context::{ContextFile, ContextFiles};
use manifatura::kit::task::{Progress, Task};
use manifatura::kit::{self, Summarizer};
use manifatura::policy::{Policy, Rules};
use manifatura::sandbox::Sandbox;
use manifatura::skills::{SkillSet, Visibility};
use manifatura::snapshots::Snapshots;
use manifatura::store::JsonlStore;
use manifatura::tools::Local;
use manifatura::tools::exec::Exec;
use manifatura::{Agent, Effort, Env, Message, Runtime, Session, SessionId, Store};

use crate::paths;
use crate::provider::{Connections, Model, qualified};

pub(crate) use self::model_choice::{
    default_effort, effort_label, efforts, fit_effort, parse_effort, recorded_choice,
};
pub(crate) use self::policy::AutoMode;
#[cfg(test)]
pub(crate) use self::prompt::SYSTEM_FILE;
pub(crate) use self::prompt::{BASE, Base};
pub(crate) use self::sessions::{ago, recent_sessions, suggest_title};
pub(crate) use self::subagents::{PROJECT_AGENTS, PromptParts};

/// The name rho signs in as, and keeps its sessions under.
pub(crate) const AGENT_NAME: &str = "rho";

/// The ID for a new session. Rho chooses the algorithm; core only requires a fresh ID.
pub(crate) fn new_session_id() -> SessionId {
    SessionId::new()
}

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
    /// The context window compaction measures against, instead of the model's own.
    pub(crate) context_window: Option<u32>,
    /// Your rules and skill directories from `config.toml`.
    pub(crate) rules: Rules,
    pub(crate) compat: Vec<paths::Compat>,
    pub(crate) skill_dirs: Vec<PathBuf>,
    /// Which of your variables commands get, from `[commands.env]`.
    pub(crate) command_env: paths::CommandEnv,
    /// Your hooks, from `[hooks]`.
    pub(crate) hooks: crate::hooks::HooksConfig,
    /// What starting up changed, such as old config files folded into `config.toml`, for the screen.
    pub(crate) notices: Vec<String>,
    /// Headless mode (`rho -p`): calls the rules ask about suspend, kept in `Storage` by `Durable`,
    /// instead of waiting on an approval on the screen.
    pub(crate) headless: bool,
    /// Run commands without rho's sandbox, for use inside an isolated container.
    pub(crate) no_sandbox: bool,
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
    live_skills: skills::LiveSkills,
    /// The session whose turn last failed for want of room, even after a summary.
    pub(crate) overflowed: Overflowed,
    /// The subagents behind the `task` tool, which `/name task` also starts.
    pub(crate) subagents: Task,
    /// What the running subagents do, event by event, for the screen to follow them.
    pub(crate) progress: Option<tokio::sync::mpsc::UnboundedReceiver<Progress>>,
    /// The files as each turn found them, for `/rewind`.
    pub(crate) snapshots: Snapshots,
    /// Where each call of the batch in flight is kept, for turns that survive a restart.
    pub(crate) journal: Arc<dyn Storage>,
    /// The journal `Actions` keeps calls in, and the waits answered from the command line.
    pub(crate) durable: Durable,
    /// Media attachment hooks (`Content::Media`) for `@path` and `--attach`.
    pub(crate) media: media::MediaContext,
    /// Where the tools act.
    pub(crate) env: Arc<dyn Env>,
    /// The sandbox, described.
    pub(crate) sandbox: String,
    /// The MCP servers in the config, and where each stands.
    pub(crate) servers: Vec<crate::mcp::Server>,
    /// Your hooks, as `/hooks` lists them.
    pub(crate) hooks: Vec<crate::hooks::Listed>,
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
    /// The connected providers' models, once listed, and the one in use.
    pub(crate) models: Vec<Model>,
    pub(crate) model: String,
    pub(crate) effort: Option<Effort>,
    /// The providers connected, whose models `registry` routes to; it changes as they connect and disconnect.
    pub(crate) connections: Connections,
    pub(crate) registry: manifatura::providers::Models,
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

    /// Keep the live connections and the agent's tool list in sync.
    pub(crate) fn set_mcp_status(&mut self, name: &str, status: crate::mcp::Status) {
        let Some(server) = self.servers.iter_mut().find(|server| server.name == name) else {
            return;
        };
        self.mcp_connections.update(name, &status);
        server.status = status;
        self.agent = tools::with_server_tools(
            self.agent.clone(),
            name,
            server.tools(),
            &self.base.text,
            &self.context,
            &self.skills,
            self.env.as_ref(),
        );
    }
}

/// Builds the agent: its env, tools, instructions and hooks, the runtime, and the session to open.
pub(crate) async fn prepare(
    cwd: PathBuf,
    store: Arc<JsonlStore>,
    journal: Arc<dyn Storage>,
    options: ChatOptions,
    mcp: Vec<(String, crate::mcp::Entry)>,
    connections: Result<Connections>,
) -> Result<Prepared> {
    let mut problems = options.notices.clone();
    let connections = connections.unwrap_or_else(|error| {
        problems.push(format!(
            "could not read the provider connections: {error:#}"
        ));
        Connections::default()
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
            .map_or_else(new_session_id, |latest| latest.id.clone()),
        _ => new_session_id(),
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
    // A flag, else what the session chose (the model's default included), else the config's.
    let effort = options
        .effort
        .or_else(|| recorded_effort.map_or(options.default_effort, Option::from));

    let local = options.command_env.apply(Local::new(&cwd)?);
    let env: Arc<dyn Env> = if options.no_sandbox {
        Arc::new(local)
    } else {
        Arc::new(
            Sandbox::new(local)
                .context("starting the sandbox")?
                .protect(".rho")
                .allow_unsandboxed(true),
        )
    };
    let sandbox = env.describe();
    // Without a sandbox there is nothing to leave, so the model isn't offered a way out of one.
    let exec = Exec::new().escalation(!options.no_sandbox);
    let mut tools = tools::built_in(&exec);
    let (progress, watched) = tokio::sync::mpsc::unbounded_channel();
    let project = paths::project_config(&cwd)?;
    let config_path = paths::config_path();
    let workspace_rules =
        crate::trust::WorkspaceRules::load(&paths::config_dir(), &cwd, project.rules.clone())?;
    let auto = AutoMode::default();
    let policy = policy::policy(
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
    let skills = skills::skill_sources(
        home.as_deref().map(Path::new),
        &paths::config_dir(),
        &options.compat,
        &options.skill_dirs,
    );
    if let Some(home) = &home {
        files = files.home(home);
    }
    let nested_files = files.clone();
    let files = files.load(&*env).await;
    let skills = skills.load(&*env).await;
    // AGENTS.md files below the working directory, or in other repositories, follow as the agent reaches them; not
    // those of the skills it reads or of rho's own config.
    let nested_files = {
        let mut skip: Vec<PathBuf> = skills
            .skills()
            .iter()
            .filter_map(|s| s.dir.clone())
            .collect();
        skip.push(paths::config_dir());
        let cwd = cwd.clone();
        nested_files.nested(move |call| tools::touched_outside(call, &cwd, &skip))
    };
    let skill_overrides = paths::WorkspaceOverrides::skills(&paths::config_dir(), &cwd)?;
    let mut disabled_skills = BTreeSet::new();
    for skill in skills.skills() {
        if skill_overrides.disabled(&skill.name)? {
            disabled_skills.insert(skill.name.clone());
        }
    }
    let skills = skills.with_visibility(skills::effective_visibility(
        &project.skills,
        &disabled_skills,
    ));
    let live_skills = skills::LiveSkills::default();
    live_skills.update(&skills);
    problems.extend(skills::problems(&skills).cloned());
    let parts = PromptParts {
        files: files.clone(),
        skills: skills.clone(),
        cwd: cwd.clone(),
        scratch: env.temp_dir().to_owned(),
    };
    let known = tools::known(&tools);
    let subagents = subagents::subagents(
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

    // MCP tools are added as servers connect. Install their catalog even if all are disabled.
    let deferred = tools.iter().any(|tool| tool.is_deferred()) || !servers.is_empty();

    tools.extend(skills.tool());
    let (base, problem) = Base::load(&paths::config_dir());
    problems.extend(problem);
    let instructions = prompt::instructions(&base.text, &tools, &files, &skills, env.as_ref());

    // rho's own repository, outside the workspace: git writes there unsandboxed, which only rho asks for.
    let snapshots = Snapshots::new(paths::snapshots_dir(&cwd)).unsandboxed(true);
    let durable = Durable::new(
        journal.clone(),
        Some(env!("CARGO_PKG_VERSION").into()),
        on_resume,
    );
    let media = media::MediaContext::default();
    let approvals = Approvals::new();
    let mcp_connections = crate::mcp::Connections::default();
    let summarizer = Arc::new(Summarizer::default());
    let overflowed = Overflowed::default();
    let (hook_bundles, hooks_listed) = options
        .hooks
        .build(&cwd)
        .context("[hooks] in config.toml")?;
    let registry = manifatura::providers::Models::new();
    connections.register(&registry);
    let mut agent = Agent::new(instructions)
        .name(AGENT_NAME)
        .model(model.clone())
        .tools(tools)
        // Context use between the provider's reports, for compaction and the status line.
        .estimator(kit::tokens::Chars)
        // An aborted turn waits this long for a tool that ignores its abort.
        .abort_grace(std::time::Duration::from_secs(5));
    if let Some(tokens) = options.context_window {
        agent = agent.context_window(tokens);
    }
    if let Some(effort) = effort {
        agent = agent.reasoning(effort);
    }
    // Keep live MCP guidance out of the fixed prompt. The catalog lists and searches the live tool set, less the
    // tools a rule denies as a whole.
    agent = agent
        // A runaway turn stops; rate limits and the provider's own failures are tried again.
        .hooks(kit::max_steps(200))
        // A reply the provider cut off at its output limit isn't the model's last word.
        .hooks(kit::continue_cut_off(
            "Your last reply was cut off at the output limit. Continue from where you stopped.",
        ))
        .hooks(kit::retry())
        .hooks(kit::system_delta())
        .hooks(mcp_connections.hooks())
        .hooks(policy.hide_denied());
    if deferred {
        // The catalog says what each connected server reaches, so the model can tell which tools own a resource.
        let described = mcp_connections.clone();
        agent = agent.hooks(kit::catalog_with(move |server| {
            described.description(server)
        }));
    }
    let agent = agent
        .hooks(live_skills.hooks())
        // A skill already in the context is not loaded again.
        .hooks(skills.hooks())
        // After a restart, the calls a turn left unanswered go back through the journal.
        .hooks(durable.hooks())
        // Headless, a call the rules would ask about waits in the journal, answered by `rho approve` or `rho deny`;
        // interactive, it asks you. A redirect `web_fetch` asks about is decided as a fetch of where it goes.
        .hooks(if options.headless {
            durable.gates([crate::headless::policy_gate(policy.clone())])
        } else {
            policy.hooks(&approvals)
        })
        .hooks(exec.hooks())
        // Your hooks from `[hooks]`: what they refuse is refused, what they add the model reads.
        .hooks(
            hook_bundles
                .iter()
                .fold(manifatura::Hooks::new(), |all, b| all.and(b.hooks())),
        )
        .hooks(snapshots.hooks())
        .hooks(media.hooks())
        .hooks(nested_files)
        // Older turns' tool results stay in the session but out of the requests; a summary is asked for only past
        // 85% of the window, or when the provider still finds the request too long.
        .hooks(kit::compaction::drop_old_results())
        .hooks(kit::compaction::auto(0.85, summarizer.clone()))
        .hooks(kit::compaction::on_overflow(summarizer))
        // Last of the result hooks: what the model reads for a failed call, marked as an error.
        .hooks(failures::tool_results())
        .hooks(overflow_seen(&overflowed))
        // Each call's cost, saved in its session as it lands.
        .hooks(crate::pricing::global().hooks());

    let runtime = Runtime::builder()
        // `run_tool` becomes a call of the tool it names before any hook sees it.
        .provider(kit::CatalogProvider::new(registry.clone()))
        // Each call is kept in the journal: a restart replays what finished, and subagents inherit it.
        .runner(Actions::new(durable.clone()))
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
        journal,
        durable,
        media,
        env,
        sandbox,
        servers,
        hooks: hooks_listed,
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
        connections,
        registry,
        base,
    })
}

/// What a resumed call does: one that finished, even under an earlier rho, is replayed; one a crash left started
/// runs again if its tool only reads and it has started fewer than three times; anything else waits for you
/// (`durable.interrupted`), since it may have changed something already.
pub(crate) async fn on_resume(r: Resuming) -> Resume {
    let call = &r.call;
    match call.name.as_str() {
        // What a call did under an earlier rho still holds.
        _ if r.finished => Resume::Replay,
        // Safe to repeat, unless it keeps bringing rho down.
        "read" | "grep" | "glob" | "web_fetch" | "find_tools" | "skill" if r.starts < 3 => {
            Resume::RunAgain
        }
        _ => Resume::Suspend {
            kind: "durable.interrupted".into(),
            data: serde_json::json!({
                "call_id": call.id, "tool": call.name, "input": call.input, "starts": r.starts,
            }),
        },
    }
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
