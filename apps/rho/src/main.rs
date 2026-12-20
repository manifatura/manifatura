//! rho: a coding agent in the terminal. Built on manifatura: its commands run in a sandbox,
//! and it asks before a command leaves it.

mod agent;
mod cli;
mod connect;
mod headless;
mod hooks;
mod mcp;
mod paths;
mod pricing;
mod provider;
mod tools;
mod trust;
mod ui;

use std::io::IsTerminal;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use manifatura::Store;
use manifatura::store::JsonlStore;

use agent::{ChatOptions, recent_sessions};
use ui::logs::{LogSink, Logs};

/// A coding agent in the terminal.
#[derive(Parser)]
#[command(name = "rho", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Continue the latest session in this directory.
    #[arg(short, long)]
    r#continue: bool,
    /// Resume a session by ID, or list this directory's sessions without one.
    #[arg(long, value_name = "ID", num_args = 0..=1)]
    resume: Option<Option<String>>,
    /// The model to use for this run, e.g. openai/gpt-5.2 (`rho models` lists the active connection's models).
    #[arg(short, long)]
    model: Option<String>,
    /// How much the model reasons: off, low, medium or high.
    #[arg(long)]
    effort: Option<String>,
    /// Keep a log, behind a button on the screen.
    #[arg(long)]
    logs: bool,
    /// Run one turn headlessly without a terminal, printing the reply to stdout. Pass `-` to read
    /// the prompt from stdin, or `""` with `--resume` to continue an interrupted/approved turn.
    #[arg(short = 'p', long = "print", value_name = "PROMPT")]
    print: Option<String>,
    /// With `-p` or `waits`: emit newline-delimited JSON instead of plain text.
    #[arg(long)]
    json: bool,
    /// Attach an image, PDF, or audio file/URL to a headless prompt (repeatable).
    #[arg(long = "attach", value_name = "PATH_OR_URL")]
    attach: Vec<String>,
    /// With `-p`: enable auto mode for this headless run (guards still suspend for approval).
    #[arg(long)]
    auto: bool,
    /// With `-p`: run commands without rho's sandbox. Use only inside an isolated container.
    #[arg(long)]
    no_sandbox: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Connect a provider, disconnect, or show the active connection.
    Auth {
        #[command(subcommand)]
        command: cli::Auth,
    },
    /// The MCP servers in your config: add, list and remove them, sign in to those that ask.
    Mcp {
        #[command(subcommand)]
        command: cli::Mcp,
    },
    /// List models for the active connection.
    Models,
    /// Print rho's own instructions, to start a `system.md` of yours in rho's config directory.
    Prompt,
    /// List pending durable approvals in this directory.
    Waits,
    /// Approve a pending headless tool call by wait token.
    Approve {
        /// Wait token printed when a headless turn suspended (`rho waits` lists them).
        token: String,
    },
    /// Deny a pending headless tool call by wait token.
    Deny {
        /// Wait token printed when a headless turn suspended (`rho waits` lists them).
        token: String,
        /// Why the call was denied (shown to the model on resume).
        #[arg(long, default_value = "denied by user")]
        reason: String,
    },
    /// `rho auth login`, as it was called before.
    #[command(hide = true)]
    Login,
    /// `rho auth logout`, as it was called before.
    #[command(hide = true)]
    Logout,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    match cli.command {
        Some(Command::Auth { command }) => runtime.block_on(cli::auth(command)),
        Some(Command::Mcp { command }) => runtime.block_on(cli::mcp(command)),
        Some(Command::Login) => runtime.block_on(cli::auth(cli::Auth::Login)),
        Some(Command::Logout) => runtime.block_on(cli::auth(cli::Auth::Logout)),
        Some(Command::Prompt) => {
            println!("{}", agent::BASE.trim());
            Ok(())
        }
        Some(Command::Waits) => runtime.block_on(async {
            let cwd = std::env::current_dir()?;
            let journal: Arc<dyn manifatura::durable::Storage> = Arc::new(
                manifatura::durable::FileStorage::open(paths::journal_dir(&cwd))
                    .context("opening the turn journal")?,
            );
            headless::waits(&journal, cli.json).await
        }),
        Some(Command::Approve { token }) => runtime.block_on(async {
            let cwd = std::env::current_dir()?;
            let journal: Arc<dyn manifatura::durable::Storage> = Arc::new(
                manifatura::durable::FileStorage::open(paths::journal_dir(&cwd))
                    .context("opening the turn journal")?,
            );
            headless::approve(&journal, &token).await
        }),
        Some(Command::Deny { token, reason }) => runtime.block_on(async {
            let cwd = std::env::current_dir()?;
            let journal: Arc<dyn manifatura::durable::Storage> = Arc::new(
                manifatura::durable::FileStorage::open(paths::journal_dir(&cwd))
                    .context("opening the turn journal")?,
            );
            headless::deny(&journal, &token, &reason).await
        }),
        Some(Command::Models) => runtime.block_on(async {
            let connections = provider::Connections::load()?;
            if connections.get(provider::Kind::Vertex).is_some()
                || connections.get(provider::Kind::Gemini).is_some()
            {
                pricing::load(paths::cache_dir()).await;
            }
            let registry = manifatura::providers::Models::new();
            connections.register(&registry);
            let (models, problems) = connections.models(&registry).await;
            for m in &models {
                println!("{:<39} {}", m.slug, m.display_name);
            }
            for problem in &problems {
                eprintln!("could not list models: {problem}");
            }
            anyhow::ensure!(
                !connections.is_empty(),
                "no provider connected; run rho auth login"
            );
            Ok(())
        }),
        None => chat(cli, runtime),
    }
}

fn chat(cli: Cli, runtime: tokio::runtime::Runtime) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let store = Arc::new(JsonlStore::new(paths::sessions_dir(&cwd))?);
    let journal: Arc<dyn manifatura::durable::Storage> = Arc::new(
        manifatura::durable::FileStorage::open(paths::journal_dir(&cwd))
            .context("opening the turn journal")?,
    );
    if cli.resume == Some(None) {
        let sessions = runtime.block_on(recent_sessions(store.as_ref()))?;
        if sessions.is_empty() {
            println!("No sessions in this directory yet.");
        }
        for session in sessions {
            println!("{}  {}", session.id.as_str(), agent::ago(session.updated));
        }
        return Ok(());
    }
    if let Some(prompt) = cli.print {
        let notices = paths::migrate(&cwd);
        let config = paths::config()?;
        let parse = |e: Option<String>| {
            e.map(|e| agent::parse_effort(&e))
                .transpose()
                .map_err(anyhow::Error::msg)
        };
        let options = ChatOptions {
            resume_latest: cli.r#continue,
            resume: cli.resume.flatten(),
            model: cli.model,
            effort: parse(cli.effort)?,
            default_model: config.model,
            default_effort: parse(config.effort)?,
            context_window: config.context_window,
            rules: config.rules,
            compat: config.compat,
            skill_dirs: config.skill_dirs,
            command_env: config.commands.env,
            hooks: config.hooks.clone(),
            notices,
            headless: true,
            no_sandbox: cli.no_sandbox,
        };
        let mut mcp: Vec<_> = config.mcp.into_iter().collect();
        if !mcp.is_empty() {
            let overrides = paths::McpOverrides::new(&paths::config_dir(), &cwd)?;
            for (name, entry) in &mut mcp {
                overrides.apply(name, entry)?;
            }
        }
        let code = runtime.block_on(headless::run(
            cwd,
            store,
            journal,
            options,
            mcp,
            headless::HeadlessOptions {
                prompt,
                json: cli.json,
                attach: cli.attach,
                auto: cli.auto,
            },
        ))?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    anyhow::ensure!(
        !cli.no_sandbox,
        "--no-sandbox is only for headless runs (-p)"
    );
    anyhow::ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "rho needs a terminal"
    );
    let notices = paths::migrate(&cwd);
    let config = paths::config()?;
    // The colours come first, so even a problem starting up shows in them.
    let mut notices = notices;
    let themes = ui::theme::Themes::load(&paths::config_dir().join("themes"), &mut notices);
    match themes.resolve(config.theme.as_deref()) {
        Ok((theme, name)) => ui::theme::set(theme, &name),
        Err(problem) => notices.push(problem),
    }
    let parse = |e: Option<String>| {
        e.map(|e| agent::parse_effort(&e))
            .transpose()
            .map_err(anyhow::Error::msg)
    };
    let options = ChatOptions {
        resume_latest: cli.r#continue,
        resume: cli.resume.flatten(),
        model: cli.model,
        effort: parse(cli.effort)?,
        default_model: config.model,
        default_effort: parse(config.effort)?,
        context_window: config.context_window,
        rules: config.rules,
        compat: config.compat,
        skill_dirs: config.skill_dirs,
        command_env: config.commands.env,
        hooks: config.hooks.clone(),
        notices,
        headless: false,
        no_sandbox: false,
    };
    let ui_options = ui::UiOptions {
        logs: cli.logs,
        mouse: config.mouse.unwrap_or(true),
        themes,
        sidebar: config.sidebar.unwrap_or(false),
        verbosity: config.verbosity.unwrap_or_default(),
    };
    let mut mcp: Vec<_> = config.mcp.into_iter().collect();
    if !mcp.is_empty() {
        let overrides = paths::McpOverrides::new(&paths::config_dir(), &cwd)?;
        for (name, entry) in &mut mcp {
            overrides.apply(name, entry)?;
        }
    }
    let (sink, mut logs) = ui::logs::channel();
    start_logging(cli.logs, sink);
    let start = ui::Start {
        cwd,
        store: store.clone(),
        journal,
        options,
        ui: ui_options,
        mcp,
    };
    let (session, chatted) = runtime.block_on(ui::run(start, &mut logs));
    // Only a session that was used is kept, and worth coming back to.
    let session = session.filter(|id| {
        runtime
            .block_on(store.list())
            .is_ok_and(|sessions| sessions.iter().any(|s| s.id == *id))
    });
    drop(runtime);
    if let Some(id) = session {
        // The screen may leave the cursor mid-line.
        println!(
            "\r\x1b[2KSession {} · continue it with: rho --resume {}",
            id.as_str(),
            id.as_str()
        );
    }
    logs_rest(logs);
    chatted.context("rho stopped")
}

/// Sends the log to the screen: rho's own lines at info, the libraries' problems only.
fn start_logging(on: bool, sink: LogSink) {
    use tracing_subscriber::Layer;
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let level = if on {
        LevelFilter::INFO
    } else {
        LevelFilter::WARN
    };
    let ours = Targets::new()
        .with_default(LevelFilter::WARN)
        .with_target("rho", level);
    let log = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_writer(sink)
        .with_ansi(false)
        .without_time()
        .with_level(false);
    tracing_subscriber::registry()
        .with(log.with_filter(ours))
        .init();
}

fn logs_rest(mut logs: Logs) {
    logs.print_rest();
}
