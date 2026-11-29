//! rho: a coding agent in the terminal, on your ChatGPT plan. Built on manifatura: its commands run in a sandbox,
//! and it asks before a command leaves it.

mod agent;
mod cli;
mod mcp;
mod paths;
mod plan;
mod ui;

use std::io::IsTerminal;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use manifatura::Store;
use manifatura::store::JsonlStore;

use agent::{ChatOptions, recent_sessions};
use ui::logs::{LogSink, Logs};

/// A coding agent in the terminal, on your ChatGPT plan.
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
    /// The model to use (`rho models` lists them); the plan's first otherwise.
    #[arg(short, long)]
    model: Option<String>,
    /// How much the model reasons: off, low, medium or high.
    #[arg(long)]
    effort: Option<String>,
    /// Keep a log, behind a button on the screen.
    #[arg(long)]
    logs: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in with ChatGPT, sign out, or see who is signed in.
    Auth {
        #[command(subcommand)]
        command: cli::Auth,
    },
    /// The MCP servers in your config: add, list and remove them, sign in to those that ask.
    Mcp {
        #[command(subcommand)]
        command: cli::Mcp,
    },
    /// The models your plan offers.
    Models,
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
        Some(Command::Models) => runtime.block_on(async {
            for m in agent::sign_in().models().await? {
                println!("{:<24}{}", m.slug, m.display_name);
            }
            Ok(())
        }),
        None => chat(cli, runtime),
    }
}

fn chat(cli: Cli, runtime: tokio::runtime::Runtime) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let store = Arc::new(JsonlStore::new(paths::sessions_dir(&cwd))?);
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
    anyhow::ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "rho needs a terminal"
    );
    if agent::sign_in().account().is_none() {
        println!("rho runs on your ChatGPT plan; sign in first.");
        // No pasting here: a thread left reading the terminal would take the chat's keys. `rho auth login` can.
        runtime.block_on(cli::login(false))?;
    }
    let notices = paths::migrate(&cwd);
    let config = paths::config()?;
    // The colours come first, so even a problem starting up shows in them.
    let mut notices = notices;
    match ui::theme::resolve(config.theme.as_deref(), &config.themes) {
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
        logs: cli.logs,
        mouse: config.mouse.unwrap_or(false),
        themes: config.themes,
        sidebar: config.sidebar.unwrap_or(false),
        verbosity: config.verbosity.unwrap_or_default(),
        context_window: config.context_window,
        rules: config.rules,
        compat: config.compat,
        agents: config.agents,
        notices,
    };
    let mcp: Vec<_> = config.mcp.into_iter().collect();
    let (sink, mut logs) = ui::logs::channel();
    start_logging(cli.logs, sink);
    let start = ui::Start {
        cwd,
        store: store.clone(),
        options,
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
