//! The chat streams into a scrollable transcript above pinned controls. On exit, the transcript
//! goes into native scrollback. Approvals come from the agent's `Approvals` and are answered by id;
//! background commands come from its `Exec`.

mod approval;
mod block;
mod files;
mod layout;
mod listing;
pub(crate) mod logs;
mod mcp;
mod models;
mod palette;
mod rewind;
mod screen;
mod sidebar;
mod skills;
mod tasks;
mod text;
pub(crate) mod theme;
mod view;

pub(crate) use view::{Verbosity, clip};

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{
    self as terminal_events, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste,
    EnableMouseCapture, Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::{SynchronizedUpdate, execute, terminal};
use manifatura::kit::{Answer, ApprovalEvent};
use manifatura::skills::Skill;
use manifatura::subagents::Progress;
use manifatura::tools::exec::{EXEC_TOOL, ExecEvent, STDIN_TOOL};
use manifatura::{Abort, Effort, Event, Session, SessionId, SessionMeta};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui_textarea::{TextArea, WrapMode};
use tokio::sync::{broadcast, mpsc};
use tokio::task::{AbortHandle, Id, JoinError, JoinSet};

use self::approval::Ask;
use self::logs::{LogLine, Logs};
use self::mcp::McpPicker;
use self::models::ModelPicker;
use self::rewind::{Outcome, Point, Restore, Rewind};
use self::screen::Transcript;
use self::skills::SkillsPicker;
use self::tasks::{Action, Child, Tasks};
use self::view::{Activity, Item, Level, View, agent_message, dim, tokens, typed};
use crate::agent::{
    ChatOptions, Prepared, ago, default_effort, effort_label, efforts, fit_effort, parse_effort,
    recent_sessions,
};
use crate::connect::{Action as ConnectAction, Dialog};
use crate::provider::{Connection, Method, qualified};

const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
const KEPT_LOG_LINES: usize = 200;
/// The commands, their argument and what they do, for completion and `/help`.
const COMMANDS: &[(&str, &str, &str)] = &[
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
    ("/status", "", "model, session, sandbox and plan"),
    (
        "/mcp",
        "",
        "manage MCP servers; /mcp grants lists workspace approvals and read-only tools",
    ),
    (
        "/skills",
        "",
        "the skills: who sees each; start one with /skill:name",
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
const MAX_COMPLETIONS: usize = 8;
/// What a server started or signed in to from `/mcp` reports.
enum McpEvent {
    Started(String, Id, crate::mcp::Status),
    SignedIn(String, Result<(), String>),
}

/// The prompt that wakes the agent when a command it left in the background exits; the exec hook's note before
/// its first step says which command and how it ended.
const WAKE: &str = "A command you left running in the background has exited; the note says which. If the task \
                    depends on it, carry on; otherwise say in a line what happened.";

/// One way to complete what is typed.
#[derive(Clone, Debug)]
struct Completion {
    /// The input it becomes.
    text: String,
    label: String,
    about: String,
    /// The list's group for it: commands, agents, skills, or the command whose argument it is.
    group: &'static str,
    /// Whether Enter on it runs it straight away (it needs no argument).
    runs: bool,
}

/// How many log lines the open panel shows.
const LOG_PANEL: usize = 10;
const LOG_BUTTON: &str = " logs ";

/// Everything the screen needs to start; the agent is set up once it is up.
pub(crate) struct Start {
    pub(crate) cwd: PathBuf,
    pub(crate) store: Arc<manifatura::store::JsonlStore>,
    pub(crate) options: ChatOptions,
    /// The MCP servers to start beside it.
    pub(crate) mcp: Vec<(String, crate::mcp::Entry)>,
}

/// A sign-in to an MCP server, waiting for the browser or for the address it ended on to be pasted.
pub(super) struct McpSignIn {
    pub(super) name: String,
    pub(super) url: String,
    pub(super) paste: manifatura::mcp::oauth::Paste,
    /// What is typed or pasted, and why the last one was refused.
    pub(super) address: String,
    pub(super) problem: Option<String>,
    pub(super) started: std::time::Instant,
    task: tokio::task::JoinHandle<()>,
}

type TitleSuggestion = (Session, String);

struct App {
    transcript: Transcript,
    connect: Option<Dialog>,
    login: Option<tokio::task::JoinHandle<Result<()>>>,
    view: View,
    input: TextArea<'static>,
    files: files::FilePicker,
    history: Vec<String>,
    /// The recalled entry and the draft to restore when Down reaches the end.
    browsing: Option<(usize, TextArea<'static>)>,
    log: VecDeque<LogLine>,
    /// Whether the log is kept at all (`--logs`), and whether its panel is open.
    logs: bool,
    logs_open: bool,
    /// Where the `logs` button was drawn, in terminal cells, for clicks.
    log_button: Option<Rect>,
    /// The highlighted completion, while the input is a command being typed.
    picked: usize,
    completions_hidden: bool,
    /// This directory's sessions, for the `/sessions` picker.
    sessions: Vec<SessionMeta>,
    /// The sessions named, or being named, in this run.
    named: BTreeSet<SessionId>,
    /// Suggested titles, applied on the UI loop so they cannot race deletion.
    titles: (
        mpsc::UnboundedSender<TitleSuggestion>,
        mpsc::UnboundedReceiver<TitleSuggestion>,
    ),
    /// Selected row while the session picker is open.
    resume_pick: Option<usize>,
    /// Whether the picker asks to make sure the selected session is to be deleted.
    resume_delete: bool,
    /// What is typed into the session picker's search.
    resume_query: String,
    /// The rewind picker, while it is open.
    rewind: Option<Rewind>,
    /// The approvals waiting, oldest first.
    asks: VecDeque<Ask>,
    /// Set by a first Ctrl-C with nothing to stop; a second one quits.
    armed: bool,
    tick: usize,
    quit: bool,
    abort: Option<Abort>,
    /// The agent, once it is set up.
    ready: Option<Prepared>,
    /// Initial MCP connections block sending, but not access to the local session.
    opening_mcp: JoinSet<crate::mcp::Status>,
    opening_servers: HashMap<Id, (String, AbortHandle)>,
    reconnecting_servers: HashMap<String, AbortHandle>,
    /// Enter during startup submits once, to the conversation selected at the time.
    pending_message: Option<(Option<SessionId>, String)>,
    events: Option<broadcast::Receiver<Event>>,
    approvals: Option<broadcast::Receiver<ApprovalEvent>>,
    commands: Option<broadcast::Receiver<ExecEvent>>,
    /// A subagent started with `/name task`: its name, the task, and what it reports.
    exploring: Option<(String, String, mpsc::UnboundedReceiver<Explored>)>,
    /// The `/skills` list, while it is open.
    skills_pick: Option<SkillsPicker>,
    /// `/help`, `/status` or `/rules`, while one is open.
    listing: Option<listing::Listing>,
    /// The `/mcp` list, while it is open.
    mcp_pick: Option<McpPicker>,
    /// What servers started from `/mcp` report back.
    mcp_events: (
        mpsc::UnboundedSender<McpEvent>,
        mpsc::UnboundedReceiver<McpEvent>,
    ),
    /// A sign-in to an MCP server under way, waiting as a block by the composer.
    mcp_sign: Option<McpSignIn>,
    /// The `/models` grid, or `/effort`'s row of it, while it is open.
    model_pick: Option<ModelPicker>,
    /// The model and effort `/new` starts on: the last chosen, else the config's.
    start_with: (Option<String>, Option<Effort>),
    /// The session IDs of commands left running in the background.
    background: BTreeSet<u32>,
    /// The subagents this session started, oldest first, and what each running one does.
    children: Vec<Child>,
    progress: Option<mpsc::UnboundedReceiver<Progress>>,
    /// What each task call asked, by call id, until its subagent shows up.
    asked: HashMap<String, String>,
    /// The subagent shown in place of this session, and this session's view meanwhile, which keeps its events.
    viewing: Option<usize>,
    stashed: Option<View>,
    /// The session's conversation beside a subagent shown, on a wide screen.
    beside: Transcript,
    /// The agents strip's selected row, while ↓ has it.
    strip: Option<usize>,
    /// The task panel, while it is open; its rows' screen lines, and the footer's tasks label, for clicks.
    tasks: Option<Tasks>,
    task_rows: Vec<(Rect, usize)>,
    tasks_button: Option<Rect>,
    /// The context the last model call started with, and the window.
    context: Option<(u64, Option<u32>)>,
    model: String,
    effort: Option<Effort>,
    /// Whether the sidebar shows, and your themes, for `/theme`.
    sidebar: bool,
    sidebar_area: Rect,
    sidebar_top: usize,
    bar_area: Rect,
    pointer: Option<Position>,
    themes: theme::Themes,
}

/// What a one-line input could complete to: the commands, agents and skills it begins, or a command's argument.
fn completions(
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
fn is_command(name: &str) -> bool {
    COMMANDS.iter().any(|(command, ..)| *command == name)
}

/// Runs the screen until the person quits. Returns the session to mention on the way out.
pub(crate) async fn run(start: Start, logs: &mut Logs) -> (Option<SessionId>, Result<()>) {
    let mut term = match ratatui::try_init() {
        Ok(term) => term,
        Err(error) => {
            ratatui::restore();
            return (None, Err(error.into()));
        }
    };
    let enhanced = matches!(terminal::supports_keyboard_enhancement(), Ok(true));
    let mut out = std::io::stdout();
    let _ = execute!(out, EnableBracketedPaste);
    let mouse = start.options.mouse;
    if mouse {
        let _ = execute!(out, EnableMouseCapture);
    }
    if enhanced {
        let _ = execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }

    // Poll so the input thread can stop before the shell takes over again.
    let (keys, mut input) = mpsc::unbounded_channel();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reading = stop.clone();
    let reader = std::thread::spawn(move || {
        while !reading.load(std::sync::atomic::Ordering::Relaxed) {
            if terminal_events::poll(Duration::from_millis(100)).unwrap_or(false) {
                let Ok(event) = terminal_events::read() else {
                    break;
                };
                if keys.send(event).is_err() {
                    break;
                }
            }
        }
    });

    let (session, result, transcript) = screen(&mut term, start, logs, &mut input).await;

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = reader.join();
    if enhanced {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    if mouse {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
    }
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    drop(term);
    let restored = ratatui::try_restore().and_then(|()| transcript.write(std::io::stdout().lock()));
    (session, result.and(restored.map_err(Into::into)))
}

async fn screen(
    term: &mut ratatui::DefaultTerminal,
    start: Start,
    logs: &mut Logs,
    keys: &mut mpsc::UnboundedReceiver<Input>,
) -> (Option<SessionId>, Result<()>, Transcript) {
    let Start {
        cwd,
        store,
        options,
        mcp,
    } = start;
    let mut app = App::new(cwd.clone(), &options);
    let directory = std::env::var_os("HOME")
        .and_then(|home| {
            cwd.strip_prefix(home)
                .ok()
                .map(|relative| Path::new("~").join(relative))
        })
        .unwrap_or_else(|| cwd.clone());
    app.view.push(Item::Header {
        directory: directory.display().to_string(),
    });
    app.start_mcp(&mcp);
    let mut loading = Some(tokio::spawn(crate::agent::prepare(
        cwd,
        store,
        options,
        mcp,
        Connection::load(),
    )));
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut next_frame = tokio::time::Instant::now();
    let mut interactive = false;

    let result: Result<()> = async {
        loop {
            // Apply bursts of model and tool events between frames. Input still gets an immediate
            // redraw so the next key or click sees the layout produced by the previous one.
            let draw = interactive || tokio::time::Instant::now() >= next_frame;
            if draw {
                std::io::stdout().sync_update(|_| term.draw(|f| app.draw_screen(f)))??;
                next_frame = tokio::time::Instant::now() + Duration::from_millis(33);
                interactive = false;
            }
            if app.quit {
                return Ok(());
            }
            let preparing = loading.is_some();
            let signing_in = app.login.is_some();
            tokio::select! {
                _ = tokio::time::sleep_until(next_frame), if !draw => continue,
                result = async { app.login.as_mut().expect("checked").await }, if signing_in => {
                    app.login = None;
                    match result.map_err(anyhow::Error::from).and_then(|v| v) {
                        Ok(()) => app.activate(Method::ChatGpt, None),
                        Err(e) => app.view.notice(Level::Error, format!("ChatGPT sign-in: {e}")),
                    }
                }
                input = keys.recv() => match input {
                    Some(input) => {
                        interactive = true;
                        app.input(input).await;
                    }
                    None => return Ok(()),
                },
                event = next(&mut app.events) => match event {
                    Ok(event) => app.event(event).await,
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => app.events = None,
                },
                event = next(&mut app.approvals) => match event {
                    Ok(event) => app.approval(event),
                    Err(broadcast::error::RecvError::Lagged(_)) => app.resync_approvals(),
                    Err(broadcast::error::RecvError::Closed) => app.approvals = None,
                },
                event = next(&mut app.commands) => match event {
                    Ok(event) => app.command_event(event).await,
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => app.commands = None,
                },
                Some(explored) = recv_explored(&mut app.exploring) => app.explored(explored).await,
                Some(progress) = recv(&mut app.progress) => app.progress(progress),
                Some(event) = app.mcp_events.1.recv() => app.mcp_event(event).await,
                Some(result) = app.opening_mcp.join_next_with_id(), if !preparing => app.initial_mcp_finished(result),
                // Label writes queue behind the turn. Keep drawing its events until it finishes.
                Some((session, title)) = app.titles.1.recv(), if app.abort.is_none() => app.apply_title(session, title).await,
                () = app.files.receive() => {}
                Some(line) = logs.0.recv() => app.log_line(line),
                loaded = async { loading.as_mut().expect("checked").await }, if preparing => {
                    loading = None;
                    app.ready(loaded??).await?;
                }
                _ = ticker.tick(), if app.ticking() => app.tick += 1,
            }
            app.send_pending().await;
        }
    }
    .await;
    if let Some(loading) = loading {
        loading.abort();
    }
    let id = app.ready.as_ref().map(|ready| ready.id.clone());
    // Commands left running in the background end with the chat.
    if let (Some(ready), Some(id)) = (&app.ready, &id) {
        ready.exec.kill_all(id);
    }
    app.transcript.finish(&mut app.view);
    (id, result, app.transcript)
}

/// Your messages on the session's current branch, newest first, each with the snapshot its turn took.
async fn rewind_points(session: &Session) -> Result<Vec<Point>> {
    let path = session.path().await?;
    let mut points: Vec<Point> = path
        .iter()
        .filter_map(|e| match &e.record {
            manifatura::Record::Message { message } if message.role == manifatura::Role::User => {
                Some(Point {
                    id: e.id.clone(),
                    parent: e.parent_id.clone(),
                    text: typed(&message.text()),
                    tree: manifatura::snapshots::before(&path, &e.id),
                })
            }
            _ => None,
        })
        .collect();
    points.reverse();
    Ok(points)
}

/// The calls of each subagent `parent` started, by the id of the task call that started it, read from their
/// sessions: a child's id is its parent's, a dot, and its own part.
async fn subagent_calls(ready: &Prepared, parent: &SessionId) -> HashMap<String, Vec<String>> {
    let prefix = format!("{}.", parent.as_str());
    let Ok(sessions) = ready.runtime.store().list().await else {
        return HashMap::new();
    };
    let mut calls = HashMap::new();
    for meta in sessions {
        let Some(rest) = meta.id.as_str().strip_prefix(&prefix) else {
            continue;
        };
        if rest.contains('.') {
            continue;
        }
        let child = ready.runtime.session(&ready.agent, meta.id.clone());
        let Ok(entries) = child.entries().await else {
            continue;
        };
        let call_id = entries.iter().find_map(|e| match &e.record {
            manifatura::Record::Custom { kind, data }
                if kind == manifatura::subagents::CUSTOM_KIND =>
            {
                data["call_id"].as_str().map(str::to_owned)
            }
            _ => None,
        });
        if let (Some(call_id), Ok(history)) = (call_id, child.history_so_far().await) {
            calls.insert(call_id, view::subagent_calls(history.as_ref()));
        }
    }
    calls
}

/// What `/verbosity` completes to.
fn verbosity_choices() -> Vec<(String, String)> {
    Verbosity::ALL
        .iter()
        .map(|(_, name, about)| ((*name).to_owned(), (*about).to_owned()))
        .collect()
}

/// What a subagent started with `/name task` sends the screen: the lines it logs, then its report.
enum Explored {
    Line(String),
    Done(manifatura::ToolResult),
}

/// The turn and call ids a subagent started with `/name task` shows its work under.
const DELEGATED: &str = "delegated";

/// The running subagent's next message, or never when none runs.
async fn recv_explored(
    exploring: &mut Option<(String, String, mpsc::UnboundedReceiver<Explored>)>,
) -> Option<Explored> {
    match exploring {
        Some((_, _, rx)) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The next message of `rx`, or never when there is none.
async fn recv<T>(rx: &mut Option<mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The next message of `rx`, or never when there is none.
async fn next<T: Clone>(
    rx: &mut Option<broadcast::Receiver<T>>,
) -> Result<T, broadcast::error::RecvError> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn composer() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_wrap_mode(WrapMode::Glyph);
    input.set_cursor_line_style(Style::new());
    input.set_placeholder_style(dim());
    input
}

impl App {
    fn new(cwd: PathBuf, options: &ChatOptions) -> Self {
        let mut view = View::new();
        view.verbosity = options.verbosity;
        Self {
            connect: None,
            transcript: Transcript::default(),
            login: None,
            view,
            input: composer(),
            files: files::FilePicker::new(cwd),
            history: Vec::new(),
            browsing: None,
            log: VecDeque::new(),
            logs: options.logs,
            logs_open: false,
            log_button: None,
            picked: 0,
            completions_hidden: false,
            sessions: Vec::new(),
            named: BTreeSet::new(),
            titles: mpsc::unbounded_channel(),
            resume_pick: None,
            resume_delete: false,
            resume_query: String::new(),
            rewind: None,
            listing: None,
            asks: VecDeque::new(),
            armed: false,
            tick: 0,
            quit: false,
            abort: None,
            ready: None,
            events: None,
            approvals: None,
            commands: None,
            exploring: None,
            skills_pick: None,
            mcp_pick: None,
            mcp_events: mpsc::unbounded_channel(),
            opening_mcp: JoinSet::new(),
            opening_servers: HashMap::new(),
            reconnecting_servers: HashMap::new(),
            pending_message: None,
            mcp_sign: None,
            model_pick: None,
            start_with: (
                options
                    .model
                    .clone()
                    .or_else(|| options.default_model.clone()),
                options.effort.or(options.default_effort),
            ),
            background: BTreeSet::new(),
            children: Vec::new(),
            progress: None,
            asked: HashMap::new(),
            viewing: None,
            stashed: None,
            beside: Transcript::default(),
            strip: None,
            tasks: None,
            task_rows: Vec::new(),
            tasks_button: None,
            context: None,
            model: options.model.clone().unwrap_or_default(),
            effort: options.effort,
            sidebar: options.sidebar,
            sidebar_area: Rect::default(),
            sidebar_top: 0,
            bar_area: Rect::default(),
            pointer: None,
            themes: options.themes.clone(),
        }
    }

    async fn ready(&mut self, prepared: Prepared) -> Result<()> {
        if let Some((id @ None, _)) = &mut self.pending_message {
            *id = Some(prepared.id.clone());
        }
        self.model = prepared.model.clone();
        self.effort = prepared.effort;
        if !prepared.history.is_empty() {
            self.view
                .notice(Level::Info, format!("Resumed session {}", prepared.id));
            self.view.replay(&prepared.history);
        }
        // The sandbox is in /status; only running without one is worth saying at the start.
        if !prepared.sandbox.starts_with("sandbox") {
            self.view.notice(Level::Warn, prepared.sandbox.clone());
        }
        for problem in &prepared.problems {
            self.view.notice(Level::Warn, problem.clone());
        }
        self.approvals = Some(prepared.approvals.subscribe());
        self.commands = Some(prepared.exec.subscribe());
        let mut prepared = prepared;
        self.progress = prepared.progress.take();
        self.sessions = recent_sessions(prepared.store.as_ref()).await?;
        self.ready = Some(prepared);
        self.subscribe_when_ready();
        Ok(())
    }

    fn log_line(&mut self, line: LogLine) {
        self.log.push_back(line);
        if self.log.len() > KEPT_LOG_LINES {
            self.log.pop_front();
        }
    }

    /// This session's view, whether it is shown or a subagent's is.
    pub(super) fn main_view(&mut self) -> &mut View {
        self.stashed.as_mut().unwrap_or(&mut self.view)
    }

    pub(super) fn main_view_ref(&self) -> &View {
        self.stashed.as_ref().unwrap_or(&self.view)
    }

    /// A session event: to the transcript, and the context meter.
    async fn event(&mut self, event: Event) {
        self.main_view().apply(&event);
        match &event {
            // What a task call asks names its subagent in the task list.
            Event::ActionStarted {
                call_id,
                name,
                input,
                ..
            } if name == manifatura::subagents::TASK_TOOL => {
                let asked = ["description", "prompt"]
                    .iter()
                    .find_map(|key| input[key].as_str())
                    .unwrap_or_default();
                self.asked.insert(call_id.clone(), asked.to_owned());
            }
            Event::StepStarted {
                context_tokens,
                context_window,
                ..
            } => {
                self.context = Some((*context_tokens, *context_window));
            }
            // A command a call left running is followed until it exits.
            Event::ActionResult { name, output, .. } if name == EXEC_TOOL => {
                if let Some(id) = output
                    .lines()
                    .find_map(|l| l.strip_prefix("Process running with session ID "))
                    .and_then(|id| id.trim().parse().ok())
                {
                    self.background.insert(id);
                }
            }
            Event::ActionResult { name, output, .. } if name == STDIN_TOOL => {
                // A command whose exit the model read is done with.
                if output
                    .lines()
                    .any(|l| l.starts_with("Process exited with code "))
                {
                    self.forget_finished();
                }
            }
            Event::TurnCompleted { outcome, .. } => {
                self.abort = None;
                if *outcome == manifatura::Outcome::Failed {
                    self.overflowed().await;
                }
                // A first turn is what puts a new session in the store.
                // Don't move rows under an open picker or its confirmation.
                if self.resume_pick.is_none()
                    && let Some(ready) = &self.ready
                {
                    match recent_sessions(ready.store.as_ref()).await {
                        Ok(sessions) => self.sessions = sessions,
                        Err(error) => self
                            .view
                            .notice(Level::Warn, format!("Could not list sessions: {error}")),
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether anything on the screen moves with time: a spinner, or a task's clock and output.
    fn ticking(&self) -> bool {
        self.opening_workspace()
            || self.view.is_busy()
            || self.main_view_ref().is_busy()
            || self.tasks.is_some()
    }

    fn opening_workspace(&self) -> bool {
        self.ready.as_ref().is_none_or(|ready| {
            ready
                .servers
                .iter()
                .any(|server| matches!(server.status, crate::mcp::Status::Starting))
        })
    }

    fn subscribe_when_ready(&mut self) {
        if !self.opening_workspace() && self.events.is_none() {
            self.events = self.ready.as_mut().map(Prepared::subscribe);
        }
    }

    /// A subagent's event: a new one joins the task list, and the one shown follows it.
    fn progress(&mut self, progress: Progress) {
        let at = match self.children.iter().position(|c| c.id == progress.child) {
            Some(at) => {
                self.children[at].status = progress.status;
                at
            }
            None => {
                let main = self.ready.as_ref().map(|ready| &ready.id);
                if main != Some(&progress.parent) {
                    return;
                }
                let label = self
                    .asked
                    .remove(&progress.call_id)
                    .or_else(|| self.exploring.as_ref().map(|(_, task, _)| task.clone()))
                    .unwrap_or_default();
                self.children.push(Child {
                    id: progress.child.clone(),
                    agent: progress.agent.clone(),
                    status: progress.status,
                    label,
                    started: std::time::Instant::now(),
                    doing: String::new(),
                    finished: None,
                });
                self.children.len() - 1
            }
        };
        match &progress.event {
            Event::TurnCompleted { outcome, .. } => {
                let child = &mut self.children[at];
                child.finished = Some((std::time::Instant::now(), *outcome));
                child.doing.clear();
            }
            // What it is doing now, for the agents strip.
            Event::ActionStarted { name, input, .. } => {
                self.children[at].doing = view::call_line(name, input);
            }
            _ => {}
        }
        if self.viewing == Some(at) {
            self.view.apply(&progress.event);
        }
    }

    /// Forgets the subagents of a session no longer shown.
    fn forget_children(&mut self) {
        // Back to this session's view first, if a subagent's was shown.
        if let Some(main) = self.stashed.take() {
            self.view = main;
        }
        self.children.clear();
        self.asked.clear();
        self.viewing = None;
        self.strip = None;
        self.tasks = None;
    }

    /// After a turn failed: one that no longer fit the window, even after a summary, goes back to before its
    /// message, which returns to the composer to send again once there is room.
    async fn overflowed(&mut self) {
        let Some(ready) = &self.ready else { return };
        let ours = {
            let mut overflowed = ready.overflowed.lock().unwrap();
            let ours = overflowed.as_ref() == Some(&ready.id);
            if ours {
                *overflowed = None;
            }
            ours
        };
        if !ours {
            return;
        }
        let last = rewind_points(&ready.session())
            .await
            .ok()
            .and_then(|points| points.into_iter().next());
        // Not over a draft, a subagent's screen, or a wake-up nobody typed.
        if let Some(point) = last
            .filter(|p| self.viewing.is_none() && self.text().is_empty() && p.text != typed(WAKE))
        {
            self.rewind_to(point, Restore::Conversation).await;
        }
        self.main_view().notice(
            Level::Warn,
            "the conversation no longer fits the model's window: /new, or /rewind to an earlier message",
        );
    }

    /// Drops the background commands the agent no longer keeps.
    fn forget_finished(&mut self) {
        let Some(ready) = &self.ready else { return };
        let kept: BTreeSet<u32> = ready
            .exec
            .processes(&ready.id)
            .iter()
            .map(|p| p.id)
            .collect();
        self.background.retain(|id| kept.contains(id));
    }

    fn approval(&mut self, event: ApprovalEvent) {
        match event {
            ApprovalEvent::Requested(request) => self.asks.push_back(Ask::new(request)),
            ApprovalEvent::Answered { id, .. } | ApprovalEvent::Cancelled { id, .. } => {
                self.asks.retain(|ask| ask.id() != id);
            }
            _ => {}
        }
    }

    /// After missing events, the requests still waiting are what to show.
    fn resync_approvals(&mut self) {
        if let Some(ready) = &self.ready {
            self.asks = ready
                .approvals
                .pending()
                .into_iter()
                .map(Ask::new)
                .collect();
        }
    }

    /// A command left in the background exited. While the agent works, it hears of it before its next step
    /// (the exec hook's note); while it is idle, it is woken to carry on.
    async fn command_event(&mut self, event: ExecEvent) {
        let Some(ready) = &self.ready else { return };
        let ExecEvent::Exited {
            session, id, code, ..
        } = event
        else {
            return;
        };
        if session != ready.id || !self.background.remove(&id) {
            return;
        }
        let level = if code == 0 { Level::Info } else { Level::Warn };
        let tail = if code != 0 && self.main_view_ref().verbosity == Verbosity::Normal {
            ready
                .exec
                .processes(&session)
                .iter()
                .find(|p| p.id == id)
                .map_or_else(Vec::new, |p| tasks::tail(&p.output, view::TAIL_LINES))
        } else {
            Vec::new()
        };
        if !self.main_view().command_exit(id, code, tail) {
            self.main_view().notice(
                level,
                format!("background command {id} exited with code {code}"),
            );
        }
        if self.wakes() {
            self.prompt(WAKE.into()).await;
        }
    }

    /// Whether an exit in the background starts a turn: only when nothing runs and nobody is being asked.
    fn wakes(&self) -> bool {
        self.ready.is_some()
            && self.login.is_none()
            && self.connect.is_none()
            && !self.main_view_ref().is_busy()
            && self.asks.is_empty()
            && self.abort.is_none()
            && self.exploring.is_none()
    }

    async fn input(&mut self, input: Input) {
        match &input {
            Input::Mouse(event) => {
                self.pointer = Some((event.column, event.row).into());
                if event.kind == MouseEventKind::Moved {
                    return;
                }
            }
            Input::Key(_) | Input::Paste(_) | Input::FocusLost => self.pointer = None,
            _ => {}
        }
        if matches!(input, Input::Key(_) | Input::Paste(_) | Input::FocusLost) {
            self.transcript.cancel_drag();
            self.beside.cancel_drag();
        }
        if self.sidebar_input(&input) {
            return;
        }
        if let Some(dialog) = &mut self.connect {
            if let Some(action) = dialog.input(input) {
                self.connect = None;
                if let ConnectAction::Choose(method, key) = action {
                    self.connect_method(method, key).await;
                }
            }
            return;
        }
        match input {
            Input::Key(key) if key.kind != KeyEventKind::Release => self.key(key).await,
            Input::Mouse(MouseEvent {
                kind: kind @ (MouseEventKind::ScrollUp | MouseEventKind::ScrollDown),
                column,
                row,
                ..
            }) => {
                let up = kind == MouseEventKind::ScrollUp;
                self.transcript.wheel(column, row, up);
                self.beside.wheel(column, row, up);
            }
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                ..
            }) => {
                let at = (column, row).into();
                if self.log_button.is_some_and(|button| button.contains(at)) {
                    self.logs_open = !self.logs_open;
                } else if self.tasks_button.is_some_and(|button| button.contains(at)) {
                    match self.tasks {
                        Some(_) => self.tasks = None,
                        None => self.open_tasks(),
                    }
                } else if let Some(&(_, i)) =
                    self.task_rows.iter().find(|(rect, _)| rect.contains(at))
                {
                    let action = self.tasks_click(i);
                    self.act(action).await;
                } else {
                    self.transcript.press(column, row);
                    self.beside.press(column, row);
                }
            }
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column,
                row,
                ..
            }) => {
                self.transcript.motion(column, row);
                self.beside.motion(column, row);
            }
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column,
                row,
                ..
            }) => {
                if let Some(text) = self
                    .transcript
                    .release(column, row)
                    .or_else(|| self.beside.release(column, row))
                {
                    self.copy_text(&text, "selection").await;
                }
            }
            // A pasted address goes into the sign-in that waits for it.
            Input::Paste(text) if self.mcp_sign.is_some() && self.asks.is_empty() => {
                if let Some(sign) = &mut self.mcp_sign {
                    sign.address.push_str(text.trim());
                }
            }
            Input::Paste(text)
                if self.asks.is_empty()
                    && self.resume_pick.is_none()
                    && self.rewind.is_none()
                    && self.tasks.is_none()
                    && self.skills_pick.is_none()
                    && self.listing.is_none()
                    && self.mcp_pick.is_none()
                    && self.model_pick.is_none()
                    && self.strip.is_none() =>
            {
                self.picked = 0;
                self.completions_hidden = false;
                self.input
                    .insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
            }
            _ => {}
        }
        self.files.sync(&self.input, self.completions_hidden);
    }

    async fn key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if !(ctrl && key.code == KeyCode::Char('c')) {
            self.armed = false;
        }
        if self.mcp_sign.is_some() && self.asks.is_empty() {
            return self.sign_in_key(key);
        }
        if let Some(ask) = self.asks.front_mut() {
            let answer = if ctrl && key.code == KeyCode::Char('c') {
                self.interrupt();
                Some(Answer::Deny(Some("the user interrupted".into())))
            } else {
                ask.key(key)
            };
            if let Some(answer) = answer {
                let ask = self.asks.pop_front().expect("checked");
                if let Some(ready) = &self.ready {
                    ready.approvals.answer(ask.id(), answer);
                }
            }
            return;
        }
        if let Some(rewind) = &mut self.rewind {
            match rewind.key(key) {
                Some(Outcome::Cancel) => self.rewind = None,
                Some(Outcome::Go(point, restore)) => {
                    self.rewind = None;
                    self.rewind_to(point, restore).await;
                }
                None => {}
            }
            return;
        }
        if let Some(pick) = &mut self.model_pick {
            match pick.key(key) {
                Some(models::Outcome::Cancel) => self.model_pick = None,
                Some(models::Outcome::Choose(model, effort)) => {
                    self.model_pick = None;
                    self.use_model(model, effort).await;
                }
                None => {}
            }
            return;
        }
        if let (Some(pick), Some(ready)) = (&mut self.mcp_pick, &self.ready) {
            if let Some(outcome) = pick.key(key, &ready.servers) {
                self.mcp_outcome(outcome).await;
            }
            return;
        }
        if let Some(pick) = &mut self.skills_pick {
            match pick.key(key) {
                Some(skills::Outcome::Cancel) => self.skills_pick = None,
                Some(skills::Outcome::Save(choices)) => {
                    self.skills_pick = None;
                    self.save_skills(choices);
                }
                Some(skills::Outcome::Start(name, choices)) => {
                    self.skills_pick = None;
                    self.save_skills(choices);
                    self.input = composer();
                    self.input.insert_str(format!("/skill:{name} "));
                }
                None => {}
            }
            return;
        }
        if let Some(list) = &mut self.listing {
            match list.key(key) {
                Some(listing::Outcome::Close) => self.listing = None,
                Some(listing::Outcome::Run(act)) => {
                    self.listing = None;
                    match act {
                        listing::Act::Command(command) => Box::pin(self.command(&command)).await,
                        listing::Act::Resume(id) => self.resume(SessionId::from(id.as_str())).await,
                        listing::Act::Model(model) => self.use_model(model, None).await,
                        listing::Act::Insert(text) => {
                            self.input = composer();
                            self.input.insert_str(text);
                        }
                    }
                }
                None => {}
            }
            return;
        }
        if self.tasks.is_some() {
            let action = self.tasks_key(key);
            self.act(action).await;
            return;
        }
        // A subagent's work is only to read: the keys scroll it and move between subagents.
        // The agents strip, while ↓ has it: ↑↓ select, Enter shows the one selected, Esc or ↑ past the top
        // goes back to the composer.
        if let Some(at) = self.strip {
            let last = self.agents().len().saturating_sub(1);
            match key.code {
                KeyCode::Up if at == 0 => self.strip = None,
                KeyCode::Up => self.strip = Some(at - 1),
                KeyCode::Down => self.strip = Some((at + 1).min(last)),
                KeyCode::Enter | KeyCode::Right => {
                    let target = self.agents().get(at).copied().flatten();
                    self.focus(target).await;
                }
                KeyCode::Char('t') => {
                    self.strip = None;
                    self.open_tasks();
                }
                _ => self.strip = None,
            }
            return;
        }
        // A subagent's conversation shown: Esc, or Ctrl-C on an empty composer, goes back to this session's.
        if self.viewing.is_some() {
            match (key.code, ctrl) {
                (KeyCode::Esc, _) => return self.focus(None).await,
                (KeyCode::Char('c'), true) if self.text().is_empty() => {
                    return self.focus(None).await;
                }
                _ => {}
            }
        }
        if let Some(selected) = self.resume_pick {
            let found = self.resume_found();
            let at = found.get(selected).map(|(i, _)| *i);
            // Ctrl-D asked to delete it: Enter or y does, any other key keeps it.
            if std::mem::take(&mut self.resume_delete) {
                if let Some(at) = at
                    && matches!(key.code, KeyCode::Enter | KeyCode::Char('y' | 'Y'))
                {
                    self.delete_session(at).await;
                }
                return;
            }
            let last = found.len().saturating_sub(1);
            match (key.code, ctrl) {
                (KeyCode::Char('d'), true) => self.resume_delete = at.is_some(),
                (KeyCode::Up, _) => self.resume_pick = Some(selected.saturating_sub(1)),
                (KeyCode::Down, _) => self.resume_pick = Some((selected + 1).min(last)),
                // Esc clears the search first, then closes.
                (KeyCode::Esc, _) if !self.resume_query.is_empty() => {
                    self.resume_query.clear();
                    self.resume_pick = Some(0);
                }
                (KeyCode::Esc, _) | (KeyCode::Char('c'), true) => self.resume_pick = None,
                (KeyCode::Enter, _) => {
                    self.resume_pick = None;
                    if let Some(session) = at.and_then(|at| self.sessions.get(at)) {
                        self.resume(session.id.clone()).await;
                    }
                }
                _ => {
                    if palette::typed(&mut self.resume_query, &key) {
                        self.resume_pick = Some(0);
                    }
                }
            }
            return;
        }
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.transcript.page(key.code == KeyCode::PageUp);
            return;
        }
        // Alt-↑↓ select a block of the conversation; while one is, Enter opens it in place, c copies it, @ puts it
        // in the composer and Esc lets go. Any other key lets go and does what it does.
        if key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Up | KeyCode::Down)
        {
            self.transcript
                .select(if key.code == KeyCode::Up { -1 } else { 1 });
            return;
        }
        if self.transcript.selected.is_some() {
            match key.code {
                KeyCode::Enter => return self.transcript.toggle(),
                KeyCode::Esc => return self.transcript.deselect(),
                KeyCode::Char(ch @ ('c' | '@')) if ch == '@' || !ctrl => {
                    let (text, kind) = self.transcript.chosen().expect("selected block");
                    if ch == 'c' {
                        self.copy_text(&text, &kind).await;
                    } else {
                        self.input
                            .insert_str(format!("{kind}:\n```\n{text}\n```\n"));
                    }
                    return self.transcript.deselect();
                }
                _ => self.transcript.deselect(),
            }
        }
        if self.completion_key(key) {
            return;
        }
        if !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Tab) {
            self.picked = 0;
        }
        match (key.code, ctrl) {
            (KeyCode::Char('c'), true) => {
                if self.view.is_busy() {
                    self.interrupt();
                } else if !self.text().is_empty() {
                    self.input = composer();
                    self.browsing = None;
                } else if self.armed {
                    self.quit = true;
                } else {
                    self.armed = true;
                }
            }
            (KeyCode::Char('d'), true) if self.text().is_empty() && !self.view.is_busy() => {
                self.quit = true
            }
            (KeyCode::Char('l'), true) if self.logs => self.logs_open = !self.logs_open,
            (KeyCode::Char('k'), true) => self.open_everything(None),
            (KeyCode::Char('r'), true) => Box::pin(self.command("/sessions")).await,
            (KeyCode::Esc, _) if self.view.is_busy() => self.interrupt(),
            (KeyCode::Enter, _) => {
                let newline = key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
                // A trailing backslash is a new line, for terminals that cannot tell Shift+Enter from Enter.
                let continued = self
                    .input
                    .lines()
                    .last()
                    .is_some_and(|line| line.ends_with('\\'));
                if newline || continued {
                    if continued {
                        self.input.delete_char();
                    }
                    self.input.insert_newline();
                } else {
                    self.submit_input().await;
                }
            }
            // On an empty composer, ← → step through this session and its subagents, ↓ selects in the agents strip
            // (or, with no subagents, opens the background tasks).
            (KeyCode::Left, false) if self.text().is_empty() && self.has_agents() => {
                self.cycle(-1).await
            }
            (KeyCode::Right, false) if self.text().is_empty() && self.has_agents() => {
                self.cycle(1).await
            }
            (KeyCode::Down, false)
                if self.text().is_empty() && self.browsing.is_none() && self.has_agents() =>
            {
                let shown = self
                    .agents()
                    .iter()
                    .position(|&o| o == self.viewing)
                    .unwrap_or(0);
                self.strip = Some(shown);
            }
            (KeyCode::Down, false)
                if self.text().is_empty()
                    && self.browsing.is_none()
                    && !self.task_list().is_empty() =>
            {
                self.open_tasks()
            }
            (KeyCode::Up, false) if self.input.cursor().0 == 0 => self.browse(-1),
            (KeyCode::Down, false) if self.input.cursor().0 + 1 >= self.input.lines().len() => {
                self.browse(1)
            }
            _ => {
                self.input.input(key);
            }
        }
    }

    async fn copy_text(&mut self, text: &str, kind: &str) {
        match screen::copy_to_clipboard(text).await {
            Ok(destination) => self
                .view
                .notice(Level::Info, format!("sent {kind} to {destination}")),
            Err(error) => self
                .view
                .notice(Level::Warn, format!("could not copy {kind}: {error}")),
        }
    }

    /// Saves who sees each skill for this project, and rebuilds the agent's prompt and skill tool for the sessions
    /// opened from now; the `/skill:` menu follows at once.
    fn save_skills(&mut self, choices: BTreeMap<String, manifatura::skills::Visibility>) {
        let Some(ready) = &mut self.ready else { return };
        let changed = choices
            .iter()
            .filter(|(name, seen)| ready.skills.visibility(name) != **seen)
            .count();
        if changed == 0 {
            return;
        }
        let path = ready.cwd.join(crate::paths::PROJECT_CONFIG);
        let mut all = match crate::paths::project_config(&ready.cwd) {
            Ok(project) => project.skills,
            Err(error) => {
                self.view.notice(Level::Error, format!("{error:#}"));
                return;
            }
        };
        all.extend(choices);
        if let Err(error) = crate::paths::save_skills(&path, &all) {
            self.view.notice(Level::Error, format!("{error:#}"));
            return;
        }
        ready.skills = ready.skills.clone().with_visibility(all);
        ready.agent = crate::agent::with_skills(
            ready.agent.clone(),
            &ready.context,
            &ready.skills,
            &ready.cwd,
        );
        let plural = if changed == 1 { "" } else { "s" };
        self.view.notice(
            Level::Info,
            format!(
                "Updated {changed} skill{plural} in this workspace ({}); the model sees the change from the next session (/new)",
                crate::paths::PROJECT_CONFIG
            ),
        );
    }

    /// Does what the `/mcp` list asked.
    async fn mcp_outcome(&mut self, outcome: mcp::Outcome) {
        match outcome {
            mcp::Outcome::Close => self.mcp_pick = None,
            mcp::Outcome::Tools(name) => {
                self.mcp_pick = None;
                let Some(server) = self.server(&name) else {
                    return;
                };
                // The server's tools, in the command bar: each by the name its server gives it.
                let entries: Vec<listing::Entry> = server
                    .tools()
                    .iter()
                    .map(|tool| {
                        let shown = tool
                            .remote_origin()
                            .map_or(tool.name(), |(_, original)| original);
                        let about = tool.spec().description.lines().next().unwrap_or_default();
                        listing::Entry::new("tools", shown, about).facts(tool.name())
                    })
                    .collect();
                let reach = match entries.len() {
                    1 => "1 tool".to_owned(),
                    n => format!("{n} tools"),
                };
                self.listing = Some(listing::Listing::new(
                    format!("servers › {name} › tools"),
                    reach,
                    entries,
                ));
            }
            mcp::Outcome::Reconnect(name) => self.reconnect(&name),
            mcp::Outcome::SignIn(name) => self.mcp_sign_in(&name).await,
            mcp::Outcome::Disable(name, off) => {
                let path = match &self.ready {
                    Some(ready) => ready.config_path.clone(),
                    None => return,
                };
                if let Err(error) = crate::paths::set_mcp_disabled(&path, &name, off) {
                    self.view.notice(Level::Error, format!("{error:#}"));
                    return;
                }
                if off {
                    self.cancel_initial_mcp(&name);
                    if let Some(task) = self.reconnecting_servers.remove(&name) {
                        task.abort();
                    }
                    self.set_status(&name, crate::mcp::Status::Disabled);
                    self.view.push(Item::Record {
                        kind: "mcp".into(),
                        text: format!("{name} · off"),
                        note: "until it's turned on".into(),
                    });
                } else {
                    if let Some(server) = self.server_mut(&name) {
                        server.disabled = false;
                    }
                    self.reconnect(&name);
                }
            }
        }
    }

    fn server(&self, name: &str) -> Option<&crate::mcp::Server> {
        self.ready
            .as_ref()?
            .servers
            .iter()
            .find(|server| server.name == name)
    }

    fn server_mut(&mut self, name: &str) -> Option<&mut crate::mcp::Server> {
        self.ready
            .as_mut()?
            .servers
            .iter_mut()
            .find(|server| server.name == name)
    }

    /// Starts enabled servers alongside local preparation, without waiting for either here.
    fn start_mcp(&mut self, entries: &[(String, crate::mcp::Entry)]) {
        let tokens = crate::mcp::tokens();
        for (name, entry) in entries.iter().filter(|(_, entry)| !entry.disabled) {
            let (server, entry, tokens) = (name.clone(), entry.clone(), tokens.clone());
            let task = self
                .opening_mcp
                .spawn(async move { crate::mcp::connect(&server, &entry, &tokens).await });
            self.opening_servers.insert(task.id(), (name.clone(), task));
        }
    }

    fn cancel_initial_mcp(&mut self, name: &str) {
        let id = self
            .opening_servers
            .iter()
            .find_map(|(id, (server, _))| (server == name).then_some(*id));
        if let Some((_, task)) = id.and_then(|id| self.opening_servers.remove(&id)) {
            task.abort();
        }
    }

    fn initial_mcp_finished(&mut self, result: Result<(Id, crate::mcp::Status), JoinError>) {
        let id = match &result {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        // If it was turned off, don't apply an old result, even if it was turned back on.
        let Some((name, _)) = self.opening_servers.remove(&id) else {
            return;
        };
        let status = match result {
            Ok((_, status)) => status,
            Err(error) => crate::mcp::Status::Failed(format!("mcp {name}: {error}")),
        };
        match &status {
            crate::mcp::Status::NeedsSignIn => self.view.notice(
                Level::Warn,
                format!("mcp {name} asks you to sign in: /mcp, or `rho mcp login {name}`"),
            ),
            crate::mcp::Status::Failed(problem) => self.view.notice(Level::Warn, problem.clone()),
            _ => {}
        }
        self.set_status(&name, status);
    }

    /// Starts `name` again, in the background; [`McpEvent::Started`] reports where it stands.
    fn reconnect(&mut self, name: &str) {
        let Some(server) = self.server(name).filter(|server| !server.disabled) else {
            return;
        };
        let entry = crate::mcp::Entry {
            config: server.config.clone(),
            disabled: false,
            jail: server.jail.clone(),
        };
        self.set_status(name, crate::mcp::Status::Starting);
        let (send, connecting) = (self.mcp_events.0.clone(), name.to_owned());
        let task = tokio::spawn(async move {
            let status = crate::mcp::connect(&connecting, &entry, &crate::mcp::tokens()).await;
            let _ = send.send(McpEvent::Started(connecting, tokio::task::id(), status));
        });
        if let Some(old) = self
            .reconnecting_servers
            .insert(name.to_owned(), task.abort_handle())
        {
            old.abort();
        }
    }

    /// Opens the sign-in to `name` in the browser; the address it ends on may also be pasted in the composer.
    async fn mcp_sign_in(&mut self, name: &str) {
        let Some(server) = self.server(name) else {
            return;
        };
        let config = server.config.clone();
        let login = match crate::mcp::login(name, &config).await {
            Ok(login) => login,
            Err(error) => {
                self.view.notice(Level::Error, format!("{error:#}"));
                return;
            }
        };
        self.mcp_pick = None;
        crate::cli::open_browser(login.url());
        let (url, paste) = (login.url().to_owned(), login.paste());
        let (send, owner) = (self.mcp_events.0.clone(), name.to_owned());
        let task = tokio::spawn(async move {
            let done = login.finish().await.map_err(String::from);
            let _ = send.send(McpEvent::SignedIn(owner, done));
        });
        self.mcp_sign = Some(McpSignIn {
            name: name.to_owned(),
            url,
            paste,
            address: String::new(),
            problem: None,
            started: std::time::Instant::now(),
            task,
        });
    }

    /// A key while a sign-in waits: the address is typed or pasted into its block, Enter uses it, Esc cancels.
    fn sign_in_key(&mut self, key: KeyEvent) {
        let Some(sign) = &mut self.mcp_sign else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                sign.task.abort();
                let name = sign.name.clone();
                self.mcp_sign = None;
                self.view
                    .notice(Level::Info, format!("stopped signing in to {name}"));
            }
            KeyCode::Char('c') if ctrl => {
                sign.task.abort();
                self.mcp_sign = None;
            }
            KeyCode::Enter if !sign.address.trim().is_empty() => {
                let address = sign.address.trim().to_owned();
                if !crate::mcp::is_callback(&address) {
                    sign.problem = Some(
                        "that is not the address the sign-in ends on: it starts http://127.0.0.1: or \
                         http://localhost: and has a code"
                            .into(),
                    );
                    return;
                }
                match sign.paste.submit(&address) {
                    Ok(()) => sign.problem = None,
                    Err(problem) => sign.problem = Some(problem.to_string()),
                }
            }
            KeyCode::Backspace => {
                sign.address.pop();
            }
            KeyCode::Char(c) if !ctrl => sign.address.push(c),
            _ => {}
        }
    }

    /// Sets where `name` stands, and gives the agent its tools, or takes them away.
    fn set_status(&mut self, name: &str, status: crate::mcp::Status) {
        let Some(ready) = &mut self.ready else { return };
        let Some(server) = ready.servers.iter_mut().find(|s| s.name == name) else {
            return;
        };
        if matches!(status, crate::mcp::Status::Disabled) {
            server.disabled = true;
        }
        ready.mcp_connections.update(name, &status);
        server.status = status;
        let tools = match &server.status {
            crate::mcp::Status::Connected(started) => started.tools.clone(),
            _ => Vec::new(),
        };
        ready.agent = crate::agent::with_server_tools(
            ready.agent.clone(),
            name,
            &tools,
            &ready.context,
            &ready.skills,
            &ready.cwd,
        );
        self.subscribe_when_ready();
    }

    async fn mcp_event(&mut self, event: McpEvent) {
        match event {
            McpEvent::Started(name, id, status) => {
                // Ignore a cancelled or superseded connection, even if the server is enabled again.
                if self.reconnecting_servers.get(&name).map(AbortHandle::id) != Some(id) {
                    return;
                }
                self.reconnecting_servers.remove(&name);
                let record = |text: &str, note: String| Item::Record {
                    kind: "mcp".into(),
                    text: format!("{name} · {text}"),
                    note,
                };
                let item = match &status {
                    crate::mcp::Status::Connected(started) => {
                        let n = started.tools.len();
                        record(
                            "connected",
                            format!("{n} tool{}", if n == 1 { "" } else { "s" }),
                        )
                    }
                    crate::mcp::Status::NeedsSignIn => {
                        record("needs sign-in", "/mcp to sign in".into())
                    }
                    crate::mcp::Status::Failed(problem) => {
                        Item::Notice(Level::Error, problem.clone())
                    }
                    _ => return,
                };
                self.set_status(&name, status);
                self.view.push(item);
            }
            McpEvent::SignedIn(name, done) => {
                if self.mcp_sign.as_ref().is_some_and(|s| s.name == name) {
                    self.mcp_sign = None;
                }
                match done {
                    Ok(()) => {
                        self.view.push(Item::Record {
                            kind: "sign in".into(),
                            text: name.clone(),
                            note: "connecting".into(),
                        });
                        self.reconnect(&name);
                    }
                    Err(problem) => self.view.notice(Level::Error, problem),
                }
            }
        }
    }

    /// Does what the task panel asked.
    async fn act(&mut self, action: Action) {
        match action {
            Action::Nothing => {}
            Action::Close => self.tasks = None,
            Action::Kill(id) => {
                let stopped = self
                    .ready
                    .as_ref()
                    .is_some_and(|ready| ready.exec.kill(&ready.id, id));
                if stopped {
                    self.background.remove(&id);
                    self.view
                        .notice(Level::Info, format!("stopped command {id}"));
                }
            }
            Action::Focus(i) => {
                self.tasks = None;
                self.focus(Some(i)).await;
            }
        }
    }

    fn text(&self) -> String {
        self.input.lines().join("\n")
    }

    /// A completion consumes Enter when it inserts a file or a command argument.
    /// Fully specified slash commands continue to the normal submission handler.
    fn completion_key(&mut self, key: KeyEvent) -> bool {
        let files = self.files.active();
        let options = self.completions();
        if key.code == KeyCode::Esc && (files || !options.is_empty() && !self.view.is_busy()) {
            self.completions_hidden = true;
            return true;
        }
        if !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Esc) {
            self.completions_hidden = false;
        }
        let code = match (key.code, key.modifiers) {
            (KeyCode::Char('p'), KeyModifiers::CONTROL) if files => KeyCode::Up,
            (KeyCode::Char('n'), KeyModifiers::CONTROL) if files => KeyCode::Down,
            (_, modifiers) if modifiers.contains(KeyModifiers::CONTROL) => return false,
            (code, _) => code,
        };
        let picked = self.picked.min(options.len().saturating_sub(1));
        let Some(option) = options.get(picked) else {
            return files
                && (matches!(code, KeyCode::Up | KeyCode::Down | KeyCode::Tab)
                    || code == KeyCode::Enter
                        && key.modifiers.is_empty()
                        && self.files.searching());
        };
        match code {
            KeyCode::Up => self.picked = picked.checked_sub(1).unwrap_or(options.len() - 1),
            KeyCode::Down => self.picked = (picked + 1) % options.len(),
            KeyCode::Tab => self.complete(option),
            KeyCode::Enter
                if key.modifiers.is_empty()
                    && (files || self.text().trim() != option.text.trim()) =>
            {
                self.complete(option);
                return !option.runs;
            }
            _ => return false,
        }
        true
    }

    /// Matches for the active file mention or slash command; none for a message recalled with ↑↓, so the arrows
    /// keep going through what was sent.
    fn completions(&self) -> Vec<Completion> {
        if self.browsing.is_some() {
            return Vec::new();
        }
        if self.files.active() && self.asks.is_empty() && !self.completions_hidden {
            return self
                .files
                .matches
                .iter()
                .map(|path| Completion {
                    text: path.clone(),
                    label: path.clone(),
                    about: String::new(),
                    group: "files",
                    runs: false,
                })
                .collect();
        }
        match (
            self.input.lines(),
            self.asks.is_empty() && !self.completions_hidden,
        ) {
            ([line], true) => {
                let (agents, skills): (Vec<(String, String)>, Vec<Skill>) = match &self.ready {
                    Some(ready) => (
                        ready
                            .subagents
                            .list()
                            .iter()
                            .map(|s| (s.name().to_owned(), s.description().to_owned()))
                            .collect(),
                        ready.skills.for_user().cloned().collect(),
                    ),
                    None => Default::default(),
                };
                completions(
                    line,
                    &agents,
                    &skills,
                    &[
                        ("/effort", self.effort_choices()),
                        ("/theme", self.theme_choices()),
                        ("/verbosity", verbosity_choices()),
                    ],
                )
            }
            _ => Vec::new(),
        }
    }

    fn complete(&mut self, completion: &Completion) {
        if self.files.active() {
            files::insert_path(&mut self.input, &completion.text);
        } else {
            self.input = composer();
            self.input.insert_str(&completion.text);
        }
        self.picked = 0;
    }

    /// Up and Down through what was sent before.
    fn browse(&mut self, step: isize) {
        if self.history.is_empty() {
            return;
        }
        let last = self.history.len() as isize;
        let at = self.browsing.as_ref().map_or(last, |(i, _)| *i as isize) + step;
        if at >= last {
            if let Some((_, draft)) = self.browsing.take() {
                self.input = draft;
            }
            return;
        }
        let at = at.max(0) as usize;
        match &mut self.browsing {
            Some((i, _)) => *i = at,
            None => self.browsing = Some((at, std::mem::replace(&mut self.input, composer()))),
        }
        let mut input = composer();
        input.insert_str(&self.history[at]);
        self.input = input;
    }

    fn interrupt(&mut self) {
        if let Some(abort) = &self.abort {
            abort.abort();
        }
    }

    async fn submit_input(&mut self) {
        let text = self.text().trim().to_owned();
        let Some(first) = text.split_whitespace().next() else {
            return;
        };
        // Built-in commands such as /sessions and /mcp stay interactive during startup.
        if self.opening_workspace() && !is_command(first) {
            if self.pending_message.is_some() {
                self.view.notice(
                    Level::Info,
                    "A message is already waiting; this draft has not been sent",
                );
                return;
            }
            self.pending_message = Some((self.ready.as_ref().map(|r| r.id.clone()), text));
            self.view.notice(
                Level::Info,
                "Waiting for MCP servers; your message will send when ready",
            );
        } else {
            if !text.starts_with('/') && !self.can_send().await {
                return;
            }
            self.input = composer();
            self.browsing = None;
            self.submit(text).await;
            return;
        }
        self.input = composer();
        self.browsing = None;
    }

    async fn submit(&mut self, text: String) {
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        if text.starts_with('/') {
            return self.command(&text).await;
        }
        self.send(text.clone(), text).await;
    }

    async fn send_pending(&mut self) {
        if self.pending_message.is_none() || self.opening_workspace() {
            return;
        }
        let Some((Some(id), text)) = self.pending_message.take() else {
            return;
        };
        let ready = self.ready.as_ref().expect("workspace loaded");
        if id != ready.id {
            // The destination may be a fresh conversation with no history in the store yet.
            if !self.show_session(id).await {
                self.history.push(text);
                self.view
                    .notice(Level::Warn, "Message not sent; press Up to recall it");
                return;
            }
        }
        if self.can_send().await {
            self.submit(text).await;
        } else if self.text().is_empty() {
            self.input.insert_str(text);
        } else {
            self.history.push(text);
            self.view
                .notice(Level::Info, "Message not sent; press Up to recall it");
        }
    }

    fn activate(&mut self, method: Method, key: Option<String>) {
        let result = crate::provider::choose(method, key).and_then(|_| Connection::load());
        match result {
            Ok(connection) => {
                if let Some(ready) = &mut self.ready {
                    ready.models.clear();
                    ready.router.update(&connection, &[]);
                    self.view.push(Item::Record {
                        kind: "connect".into(),
                        text: format!("OpenAI · {}", connection.label()),
                        note: "/models to choose a model".into(),
                    });
                    ready.connection = connection;
                }
            }
            Err(e) => self.view.notice(Level::Error, e.to_string()),
        }
    }

    async fn connect_method(&mut self, method: Method, key: Option<String>) {
        if method == Method::ChatGpt {
            let sign_in = crate::provider::chatgpt();
            if !sign_in.account().is_some_and(|a| a.plan_usage) {
                match sign_in.login().await {
                    Ok(login) => {
                        crate::cli::open_browser(login.url());
                        self.view.notice(Level::Info, "Finish signing in with ChatGPT in the browser. For remote sign-in, use `rho auth login`.");
                        self.login = Some(tokio::spawn(async move {
                            anyhow::ensure!(
                                login.finish().await?.plan_usage,
                                "plan usage was not allowed"
                            );
                            Ok(())
                        }));
                    }
                    Err(e) => self.view.notice(Level::Error, e.to_string()),
                }
                return;
            }
        }
        self.activate(method, key);
    }

    /// Fetch account-specific metadata only for model actions, never for local history.
    async fn load_models(&mut self, requested: &str) -> bool {
        let Some(ready) = &mut self.ready else {
            return false;
        };
        if matches!(ready.connection, Connection::Disconnected) {
            self.view
                .notice(Level::Info, "No provider connected · /connect");
            self.connect = Some(Dialog::Providers);
            return false;
        }
        let api_key = matches!(ready.connection, Connection::ApiKey { .. });
        // An explicit model must work even when the key has no list-models permission.
        if api_key && !requested.is_empty() {
            if !ready.connection.offers(&ready.models, requested) {
                self.view.notice(
                    Level::Warn,
                    format!("Invalid OpenAI model: {requested}; use /models to choose one"),
                );
                return false;
            }
            if let Some(id) = requested.strip_prefix("openai/")
                && !ready.models.iter().any(|m| m.slug == requested)
            {
                ready.models.push(crate::provider::Model::api(id));
                ready.router.update(&ready.connection, &ready.models);
            }
            return true;
        }
        if api_key || ready.models.is_empty() {
            match ready.connection.models().await {
                Ok(models) if !models.is_empty() => {
                    ready.router.update(&ready.connection, &models);
                    ready.models = models;
                }
                Ok(_) => {
                    self.view
                        .notice(Level::Warn, "This connection lists no models · /connect");
                    return false;
                }
                Err(e) => {
                    let hint = if api_key {
                        "; select a known model with /models openai/<model-id>"
                    } else {
                        ""
                    };
                    self.view
                        .notice(Level::Error, format!("Could not load models: {e}{hint}"));
                    return false;
                }
            }
        }
        true
    }

    async fn can_send(&mut self) -> bool {
        if self.opening_workspace() {
            self.view
                .notice(Level::Info, "Still opening workspace; message not sent");
            return false;
        }
        if self.login.is_some() {
            self.view.notice(
                Level::Info,
                "Waiting for ChatGPT sign-in · /connect to choose again",
            );
            return false;
        }
        if !self.load_models(&self.model.clone()).await {
            return false;
        }
        let ready = self.ready.as_ref().expect("loaded models");
        if self.model.is_empty() {
            if matches!(ready.connection, Connection::ChatGpt(_)) {
                self.model = ready.models[0].slug.clone();
            } else {
                self.model_pick = Some(ModelPicker::new(&ready.models, "", None));
                return false;
            }
        }
        if !ready.connection.offers(&ready.models, &self.model) {
            self.view.notice(
                Level::Warn,
                format!(
                    "{} is unavailable on {} · choose a model",
                    self.model,
                    ready.connection.label()
                ),
            );
            self.model_pick = Some(ModelPicker::new(&ready.models, &self.model, self.effort));
            return false;
        }
        self.effort = fit_effort(&ready.models, &self.model, &[self.effort]);
        true
    }

    /// Sends `text` to the agent, shown as `shown`: as a new turn, or while it works, before its next step.
    async fn send(&mut self, shown: String, text: String) {
        let Some(ready) = &self.ready else {
            self.view.notice(Level::Info, "still connecting");
            return;
        };
        // A subagent shown: what is typed steers it while it runs.
        if let Some(child) = self.viewing.and_then(|i| self.children.get(i)) {
            let session = ready.runtime.session(&ready.agent, child.id.clone());
            let agent = child.agent.clone();
            match child.finished.is_none() && session.steer(text) {
                true => self
                    .view
                    .push(Item::User(format!("{shown}  (sent to {agent})"))),
                false => self.view.notice(
                    Level::Info,
                    format!("{agent} has finished; Esc goes back to the session to carry on there"),
                ),
            }
            return;
        }
        if let Some((agent, _, _)) = &self.exploring {
            self.view.notice(
                Level::Info,
                format!(
                    "{agent} is still working; send this once it reports, or press Esc to stop it"
                ),
            );
            return;
        }
        if self.view.is_busy() {
            // Sent while the agent works: it reads it before its next step.
            match ready.session().steer(text) {
                true => self
                    .view
                    .push(Item::User(format!("{shown}  (sent while working)"))),
                false => self
                    .view
                    .notice(Level::Warn, "could not send that while the agent works"),
            }
            return;
        }
        self.view.push(Item::User(shown));
        self.name_session(&text);
        self.prompt(text).await;
    }

    /// The sessions the picker's search matches, best first: each one's index and where its title matched.
    fn resume_found(&self) -> Vec<(usize, Vec<u32>)> {
        let texts: Vec<String> = self
            .sessions
            .iter()
            .map(|s| format!("{}\t{}", s.label.as_deref().unwrap_or(s.id.as_str()), s.id))
            .collect();
        palette::search(&self.resume_query, &texts)
    }

    /// Deletes the picker's session `at` and its subagents. If it was current, starts a new session.
    async fn delete_session(&mut self, at: usize) {
        use manifatura::Store;
        let (Some(ready), Some(session)) = (&self.ready, self.sessions.get(at)) else {
            return;
        };
        let id = session.id.clone();
        let current = id == ready.id;
        // A background command can wake the current session while the picker is open.
        if current
            && (self.main_view_ref().is_busy()
                || self.abort.is_some()
                || self.children.iter().any(|child| child.finished.is_none()))
        {
            self.view.notice(
                Level::Info,
                "Wait for the agent and its subagents before deleting the current session",
            );
            return;
        }
        let name = session
            .label
            .clone()
            .unwrap_or_else(|| id.as_str().to_owned());
        // A subagent's session is named after its parent's: `<parent>.<agent>-<id>`.
        let prefix = format!("{}.", id.as_str());
        let deleted: Result<(), manifatura::StoreError> = async {
            for child in ready.store.list().await? {
                if child.id.as_str().starts_with(&prefix) {
                    ready.store.delete(&child.id).await?;
                    ready.exec.kill_all(&child.id);
                }
            }
            ready.store.delete(&id).await?;
            ready.exec.kill_all(&id);
            Ok(())
        }
        .await;
        if let Err(error) = deleted {
            self.view
                .notice(Level::Error, format!("could not delete {name}: {error}"));
            return;
        }
        self.named.remove(&id);
        if self
            .pending_message
            .as_ref()
            .is_some_and(|(target, _)| target.as_ref() == Some(&id))
        {
            self.pending_message = None;
        }
        self.sessions.remove(at);
        if current {
            self.resume_pick = None;
            self.resume_query.clear();
            self.new_session();
        }
        self.view.push(Item::Record {
            kind: "delete".into(),
            text: name,
            note: "with its subagents' sessions".into(),
        });
        let left = self.resume_found().len();
        self.resume_pick = self
            .resume_pick
            .filter(|_| !self.sessions.is_empty())
            .map(|at| at.min(left.saturating_sub(1)));
    }

    /// Names a session that has no name yet after `request`, in the background: the plan's small model writes a
    /// title, kept as the session's label for `/sessions`. Once a session, whether or not it works.
    fn name_session(&mut self, request: &str) {
        let Some(ready) = &self.ready else { return };
        let session = ready.session();
        if session.status().label.is_some()
            || self
                .sessions
                .iter()
                .any(|saved| saved.id == ready.id && saved.label.is_some())
            || !self.named.insert(session.id().clone())
        {
            return;
        }
        let titler = crate::agent::titler(&ready.models, &self.model, self.effort);
        let request = request.to_owned();
        let titles = self.titles.0.clone();
        tokio::spawn(async move {
            match titler.suggest(&session, &request).await {
                Ok(title) => {
                    let _ = titles.send((session, title.text().to_owned()));
                }
                Err(problem) => {
                    tracing::debug!("could not name session {}: {problem}", session.id())
                }
            }
        });
    }

    async fn apply_title(&mut self, session: Session, title: String) {
        if !self.named.contains(session.id()) {
            return;
        }
        if let Err(problem) = session.set_label(title.clone()).await {
            tracing::debug!("could not name session {}: {problem}", session.id());
        } else if self.resume_pick.is_none()
            && let Some(saved) = self.sessions.iter_mut().find(|s| &s.id == session.id())
        {
            saved.label = Some(title);
        }
    }

    /// Starts a turn for `text`, which the transcript already shows.
    async fn prompt(&mut self, text: String) {
        self.pin().await;
        let Some(ready) = &self.ready else { return };
        match ready.session().prompt(text).await {
            Ok(turn) => {
                self.abort = Some(turn.abort_handle());
                // The screen follows the session's events; the turn's own result adds nothing to them.
                tokio::spawn(async move {
                    let _ = turn.wait().await;
                });
            }
            Err(error) => self.view.notice(Level::Error, error.to_string()),
        }
    }

    async fn command(&mut self, line: &str) {
        // Commands act on this session: its conversation comes back first.
        if self.viewing.is_some() {
            self.focus(None).await;
        }
        let (command, argument) = line
            .split_once(' ')
            .map_or((line, ""), |(c, a)| (c, a.trim()));
        if matches!(command, "/exit" | "/quit") {
            self.quit = true;
            return;
        }
        if command == "/help" {
            let mut entries: Vec<listing::Entry> = listing::KEYS
                .iter()
                .map(|(key, what)| listing::Entry::new("keys", *key, *what))
                .collect();
            for (name, argument, about) in COMMANDS {
                let mut entry = listing::Entry::new(
                    "commands",
                    format!("{name} {argument}").trim_end(),
                    *about,
                );
                if argument.is_empty() {
                    entry = entry.run(listing::Act::Command((*name).to_owned()));
                }
                entries.push(entry);
            }
            let reach = format!("{} keys · {} commands", listing::KEYS.len(), COMMANDS.len());
            self.listing = Some(listing::Listing::new("keys", reach, entries));
            return;
        }
        if command == "/sidebar" {
            self.sidebar = !self.sidebar;
            return;
        }
        if command == "/theme" {
            self.switch_theme(argument);
            return;
        }
        if command == "/verbosity" {
            self.set_verbosity(argument).await;
            return;
        }
        if command == "/status" {
            let entries = self
                .status()
                .into_iter()
                .map(|(name, value)| listing::Entry::new("status", name, value))
                .collect();
            self.listing = Some(listing::Listing::new("status", self.model.clone(), entries));
            return;
        }
        if command == "/connect" && self.ready.is_some() && !self.view.is_busy() {
            if self.children.iter().any(|child| child.finished.is_none()) {
                self.view.notice(
                    Level::Info,
                    "Wait for the running subagents before changing connection",
                );
                return;
            }
            if let Some(login) = self.login.take() {
                login.abort();
            }
            self.connect = Some(Dialog::Providers);
            return;
        }
        if matches!(command, "/models" | "/effort") && !self.view.is_busy() {
            let requested = if command == "/effort" {
                self.model.clone()
            } else {
                qualified(argument)
            };
            if !self.load_models(&requested).await {
                return;
            }
        }
        let Some(ready) = &mut self.ready else {
            self.view.notice(Level::Info, "still connecting");
            return;
        };
        if command == "/tasks" {
            self.open_tasks();
            return;
        }
        if command == "/kill" {
            match argument.parse::<u32>() {
                Ok(id) if ready.exec.kill(&ready.id, id) => {
                    self.background.remove(&id);
                    self.view
                        .notice(Level::Info, format!("stopped command {id}"));
                }
                Ok(id) => self
                    .view
                    .notice(Level::Warn, format!("no command {id}; /tasks lists them")),
                Err(_) => self
                    .view
                    .notice(Level::Info, "/kill <id>: /tasks lists the commands"),
            }
            return;
        }
        if command == "/rules" {
            let rules = ready.policy.list();
            let count = rules.len();
            let mut entries: Vec<listing::Entry> = rules
                .into_iter()
                .map(|(rule, decision)| {
                    listing::Entry::new(
                        "rules",
                        format!("{decision:?}").to_lowercase(),
                        rule.to_string(),
                    )
                })
                .collect();
            entries.push(listing::Entry::new(
                "where",
                "yours",
                format!("[rules] in {}", ready.config_path.display()),
            ));
            entries.push(listing::Entry::new(
                "where",
                "workspace",
                format!(
                    "[rules] in {}: ask and deny only",
                    crate::paths::PROJECT_CONFIG
                ),
            ));
            let reach = match count {
                0 => "no rules yet".to_owned(),
                1 => "1 rule".to_owned(),
                n => format!("{n} rules"),
            };
            self.listing = Some(listing::Listing::new("rules", reach, entries));
            return;
        }
        if self.view.is_busy() {
            self.view.notice(
                Level::Info,
                format!("{command} waits until the agent is done"),
            );
            return;
        }
        // `/skill:name request` starts a skill; `/name task` hands a task to a subagent.
        if let Some(name) = command.strip_prefix("/skill:") {
            let known = ready.skills.for_user().any(|s| s.name == name);
            if known && !self.can_send().await {
                self.input.insert_str(line);
                return;
            }
            return match known {
                true => self.start_skill(name, argument, line).await,
                false => self
                    .view
                    .notice(Level::Warn, format!("no skill {name}; /skills lists them")),
            };
        }
        let agent = command.strip_prefix('/').filter(|name| {
            !is_command(command) && ready.subagents.list().iter().any(|s| s.name() == *name)
        });
        if let Some(agent) = agent {
            if !argument.is_empty() && !self.can_send().await {
                self.input.insert_str(line);
                return;
            }
            if !argument.is_empty() {
                self.pin().await;
            }
            return match argument {
                "" => self.view.notice(
                    Level::Info,
                    format!("/{agent} <task>: what to hand to the {agent} subagent"),
                ),
                task => self.delegate(agent, task, line),
            };
        }
        match command {
            "/new" => self.new_session(),
            "/sessions" => match recent_sessions(ready.store.as_ref()).await {
                Err(error) => self
                    .view
                    .notice(Level::Error, format!("Could not list sessions: {error}")),
                Ok(sessions) => {
                    self.sessions = sessions;
                    if self.sessions.is_empty() {
                        self.view
                            .notice(Level::Info, "No sessions in this directory yet");
                    } else {
                        self.resume_pick = Some(0);
                        self.resume_query.clear();
                    }
                }
            },
            "/models" => {
                if argument.is_empty() {
                    self.model_pick =
                        Some(ModelPicker::new(&ready.models, &self.model, self.effort));
                } else {
                    let model = qualified(argument);
                    if ready.connection.offers(&ready.models, &model) {
                        let effort = default_effort(&ready.models, &model);
                        self.use_model(model, effort).await;
                    } else {
                        self.view.notice(
                            Level::Warn,
                            format!("{model} is unavailable on {}", ready.connection.label()),
                        );
                    }
                }
            }
            "/effort" if argument.is_empty() => {
                self.model_pick =
                    Some(ModelPicker::effort(&ready.models, &self.model, self.effort));
            }
            "/effort" if argument == "default" => {
                match default_effort(&ready.models, &self.model) {
                    None => self.view.notice(
                        Level::Warn,
                        format!(
                            "{} has no default effort in this connection's catalog",
                            self.model
                        ),
                    ),
                    Some(effort) => self.use_model(self.model.clone(), Some(effort)).await,
                }
            }
            "/effort" => match parse_effort(argument) {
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
            "/rewind" => match rewind_points(&ready.session()).await {
                Err(error) => self
                    .view
                    .notice(Level::Error, format!("could not read the session: {error}")),
                Ok(points) if points.is_empty() => {
                    self.view.notice(Level::Info, "nothing to go back to yet")
                }
                Ok(points) => self.rewind = Some(Rewind::new(points)),
            },
            "/mcp" if !argument.is_empty() => {
                let tools = ready.agent.tool_list();
                if let ["trust-read", name] =
                    argument.split_whitespace().collect::<Vec<_>>().as_slice()
                    && ready
                        .servers
                        .iter()
                        .any(|server| matches!(server.status, crate::mcp::Status::Starting))
                    && !tools.iter().any(|tool| tool.name() == *name)
                {
                    self.view
                        .notice(Level::Info, "MCP servers are still connecting · /mcp");
                    return;
                }
                match ready.grants.manage(argument, tools) {
                    Ok(message) => self.view.notice(Level::Info, message),
                    Err(error) => self.view.notice(Level::Warn, error.to_string()),
                }
            }
            "/mcp" => {
                if ready.servers.is_empty() {
                    self.view.notice(
                        Level::Info,
                        format!(
                            "no MCP servers yet: rho mcp add <name> --url <url>, or rho mcp add <name> -- <command>; \
                             they are kept under [mcp] in {}",
                            ready.config_path.display()
                        ),
                    );
                } else {
                    self.mcp_pick = Some(McpPicker::default());
                }
            }
            "/skills" => {
                if ready.skills.is_empty() {
                    self.view.notice(
                        Level::Info,
                        "no skills; add .agents/skills/<name>/SKILL.md in this workspace or ~/.agents/skills/<name>/SKILL.md to share it across workspaces",
                    );
                } else {
                    self.skills_pick = Some(SkillsPicker::new(&ready.skills));
                }
            }
            _ => self.view.notice(
                Level::Warn,
                format!("unknown command {command}; /help lists them"),
            ),
        }
    }

    /// Starts the skill `name` from `/skill:name request`: its instructions go to the agent ahead of the request, so it
    /// needs no step to load them. The transcript shows what was typed.
    async fn start_skill(&mut self, name: &str, request: &str, line: &str) {
        let Some(ready) = &self.ready else { return };
        let Some(instructions) = ready.skills.activation(name, &*ready.env).await else {
            return;
        };
        let request = match request {
            "" => format!("Use the {name} skill."),
            request => request.to_owned(),
        };
        self.send(line.to_owned(), format!("{instructions}\n\n{request}"))
            .await;
    }

    /// Starts the subagent `agent` on `task` from `/agent task`, without waiting for the model to choose it. The
    /// transcript shows it as a task; its report then goes to the agent with the task.
    fn delegate(&mut self, agent: &str, task: &str, line: &str) {
        if self.ready.is_none() {
            return;
        }
        self.main_view().push(Item::User(line.to_owned()));
        self.main_view().apply(&Event::TurnStarted {
            turn: DELEGATED.into(),
        });
        self.main_view().apply(&Event::ActionStarted {
            turn: DELEGATED.into(),
            call_id: DELEGATED.into(),
            name: manifatura::subagents::TASK_TOOL.into(),
            input: serde_json::json!({ "agent": agent, "description": task }),
        });
        let abort = Abort::new();
        self.abort = Some(abort.clone());
        let (tx, rx) = mpsc::unbounded_channel();
        let ready = self.ready.as_ref().expect("checked");
        let (subagents, session, prompt, name) = (
            ready.subagents.clone(),
            ready.session(),
            task.to_owned(),
            agent.to_owned(),
        );
        tokio::spawn(async move {
            let lines = tx.clone();
            let log = move |line| {
                let _ = lines.send(Explored::Line(line));
            };
            let report = subagents.run(&session, &name, &prompt, &abort, log).await;
            let _ = tx.send(Explored::Done(report));
        });
        self.exploring = Some((agent.to_owned(), task.to_owned(), rx));
    }

    async fn explored(&mut self, explored: Explored) {
        let report = match explored {
            Explored::Line(text) => {
                return self.main_view().apply(&Event::ActionLog {
                    turn: DELEGATED.into(),
                    call_id: DELEGATED.into(),
                    text,
                });
            }
            Explored::Done(report) => report,
        };
        let Some((agent, task, _)) = self.exploring.take() else {
            return;
        };
        let aborted = self.abort.take().is_some_and(|abort| abort.is_aborted());
        self.main_view().apply(&Event::ActionResult {
            turn: DELEGATED.into(),
            call_id: DELEGATED.into(),
            name: manifatura::subagents::TASK_TOOL.into(),
            output: report.output.clone(),
            is_error: report.is_error,
        });
        let outcome = if aborted {
            manifatura::Outcome::Aborted
        } else {
            manifatura::Outcome::Completed
        };
        self.main_view().apply(&Event::TurnCompleted {
            turn: DELEGATED.into(),
            outcome,
            error: None,
            usage: Default::default(),
        });
        if !aborted {
            self.prompt(agent_message(&agent, &task, &report.output))
                .await;
        }
    }

    /// Goes back to before `point`: the files as its turn found them, the conversation as it was before it, or
    /// both. A conversation that goes back puts the message in the composer, to edit and send again.
    async fn rewind_to(&mut self, point: Point, restore: Restore) {
        let Some(ready) = &self.ready else { return };
        let mut files = None;
        if restore != Restore::Conversation {
            let Some(tree) = &point.tree else {
                self.view.notice(
                    Level::Warn,
                    "there is no snapshot of the files for that message",
                );
                return;
            };
            match ready.snapshots.restore(&*ready.env, tree).await {
                Ok(r) => {
                    files = Some(format!(
                        "files restored: {} written back, {} removed",
                        r.restored.len(),
                        r.removed.len()
                    ))
                }
                Err(error) => {
                    self.view.notice(
                        Level::Error,
                        format!("could not restore the files: {error}"),
                    );
                    return;
                }
            }
        }
        if restore != Restore::Code {
            match ready.session().branch(point.parent.clone()).await {
                Ok(()) => {
                    // The transcript goes back too: what came after the message is gone from the screen.
                    match ready.session().history().await {
                        Ok(history) => {
                            self.view.clear();
                            self.view.replay(&history);
                        }
                        Err(error) => self.view.notice(
                            Level::Warn,
                            format!("could not redraw the conversation: {error}"),
                        ),
                    }
                    if let Some(files) = files.take() {
                        self.view.notice(Level::Info, files);
                    }
                    let first = point.text.lines().next().unwrap_or_default();
                    self.view.notice(
                        Level::Info,
                        format!("conversation rewound to before: {first}"),
                    );
                    self.context = None;
                    self.input = composer();
                    self.input.insert_str(&point.text);
                }
                Err(error) => self
                    .view
                    .notice(Level::Error, format!("could not rewind: {error}")),
            }
        }
        if let Some(files) = files {
            self.view.notice(Level::Info, files);
        }
    }

    fn new_session(&mut self) {
        let Some(ready) = &self.ready else { return };
        let id = SessionId::new();
        // It starts on the last model and effort chosen, which its first turn records.
        self.model = self
            .start_with
            .0
            .as_deref()
            .map(qualified)
            .unwrap_or_default();
        self.effort = fit_effort(&ready.models, &self.model, &[self.start_with.1]);
        self.forget_children();
        self.view.clear();
        self.view.notice(Level::Info, format!("new session {id}"));
        self.switch(id);
    }

    async fn resume(&mut self, id: SessionId) {
        let Some(ready) = &self.ready else { return };
        // Opening an unknown ID creates a session header. Recheck the store even for a picker selection.
        match recent_sessions(ready.store.as_ref()).await {
            Ok(sessions) if sessions.iter().any(|s| s.id == id) => {}
            Ok(_) => {
                self.view.notice(
                    Level::Warn,
                    format!("No session {} here; /sessions lists them", id.as_str()),
                );
                return;
            }
            Err(error) => {
                self.view
                    .notice(Level::Error, format!("Could not list sessions: {error}"));
                return;
            }
        }
        self.show_session(id).await;
    }

    async fn show_session(&mut self, id: SessionId) -> bool {
        let Some(ready) = &self.ready else {
            return false;
        };
        if self.opening_workspace() {
            use manifatura::Store;
            match ready.store.load(&id).await {
                Ok(entries) => {
                    let (model, effort) = crate::agent::recorded_choice(&entries);
                    if let Some(model) = model {
                        self.model = qualified(&model);
                    }
                    self.effort = fit_effort(&ready.models, &self.model, &[effort, self.effort]);
                    self.view.clear();
                    self.view.replay(&manifatura::Entry::history(&entries));
                    self.switch(id);
                }
                Err(error) => {
                    self.view
                        .notice(Level::Error, format!("Could not resume session: {error}"));
                    return false;
                }
            }
            return true;
        }
        let session = ready.runtime.session(&ready.agent, id.clone());
        match session.history().await {
            Ok(history) => {
                self.forget_children();
                self.view.clear();
                self.view.replay(&history);
                let name = session
                    .status()
                    .label
                    .unwrap_or_else(|| session.id().as_str().to_owned());
                self.view.notice(
                    Level::Info,
                    format!("Resumed {name} ({} messages)", history.len()),
                );
                self.adopt_choice(&session);
                self.switch(id);
                true
            }
            Err(error) => {
                self.view
                    .notice(Level::Error, format!("Could not resume session: {error}"));
                false
            }
        }
    }

    /// Switches this session to `model` at `effort`, and makes them where new sessions start, here and in the
    /// config.
    async fn use_model(&mut self, model: String, effort: Option<Effort>) {
        let Some(ready) = &self.ready else { return };
        if model != self.model
            && let Err(error) = ready.session().set_model(model.clone()).await
        {
            self.view
                .notice(Level::Error, format!("could not switch: {error}"));
            return;
        }
        self.model = model;
        if let Some(effort) = effort.filter(|e| Some(*e) != self.effort) {
            match ready.session().set_reasoning(effort).await {
                Ok(()) => self.effort = Some(effort),
                Err(error) => self
                    .view
                    .notice(Level::Error, format!("could not set the effort: {error}")),
            }
        }
        self.start_with = (Some(self.model.clone()), self.effort);
        let label = self.effort.map(|e| effort_label(Some(e)));
        let saved = crate::paths::save_choice(&ready.config_path, &self.model, label.as_deref());
        let default =
            if self.effort.is_some() && self.effort == default_effort(&ready.models, &self.model) {
                ", its default"
            } else {
                ""
            };
        self.view.notice(
            Level::Info,
            format!(
                "{} at {} effort{default}; new sessions start on it too",
                self.model,
                effort_label(self.effort)
            ),
        );
        if let Err(error) = saved {
            self.view.notice(
                Level::Warn,
                format!("could not save it to your config: {error:#}"),
            );
        }
    }

    /// Takes on the model and effort a resumed session last chose; one that chose none keeps the current ones,
    /// which it records with its next turn.
    fn adopt_choice(&mut self, session: &Session) {
        let Some(ready) = &self.ready else { return };
        let status = session.status();
        if let Some(model) = status.session_model {
            self.model = qualified(&model);
        }
        self.effort = fit_effort(
            &ready.models,
            &self.model,
            &[status.session_reasoning, self.effort],
        );
    }

    fn switch(&mut self, id: SessionId) {
        self.events = None;
        self.abort = None;
        self.context = None;
        self.background.clear();
        if let Some(ready) = &mut self.ready {
            ready.select(id);
        }
        self.subscribe_when_ready();
    }

    /// The current model's effort levels.
    fn efforts(&self) -> Vec<(Effort, String)> {
        match &self.ready {
            Some(ready) => efforts(&ready.models, &self.model),
            None => efforts(&[], &self.model),
        }
    }

    fn effort_label(&self) -> String {
        effort_label(self.effort)
    }

    /// The model's default effort, from the plan's catalog.
    fn default_effort(&self) -> Option<Effort> {
        self.ready
            .as_ref()
            .and_then(|ready| default_effort(&ready.models, &self.model))
    }

    /// What `/theme` completes to: the built-in themes, then yours.
    fn theme_choices(&self) -> Vec<(String, String)> {
        self.themes.choices()
    }

    /// `/verbosity`: lists the levels, or switches to one, saves it as yours, and draws the conversation again at
    /// it.
    async fn set_verbosity(&mut self, name: &str) {
        let current = self.main_view_ref().verbosity;
        if name.is_empty() {
            for (level, name, about) in Verbosity::ALL {
                let mark = if level == current { "● " } else { "  " };
                self.view
                    .notice(Level::Info, format!("{mark}{name:<10}{about}"));
            }
            return;
        }
        let Some(level) = Verbosity::parse(name) else {
            self.view.notice(
                Level::Warn,
                format!("no verbosity {name}: normal or verbose"),
            );
            return;
        };
        self.main_view().verbosity = level;
        let saved = self
            .ready
            .as_ref()
            .map(|ready| crate::paths::save_verbosity(&ready.config_path, level.name()));
        // A turn under way is left as it is drawn; what comes next shows at the new level.
        let redrawn = !self.opening_workspace()
            && self.viewing.is_none()
            && !self.view.is_busy()
            && self.redraw().await;
        let when = if redrawn { "" } else { " from here on" };
        self.view.notice(
            Level::Info,
            format!("verbosity {}{when}, and in new sessions", level.name()),
        );
        if let Some(Err(error)) = saved {
            self.view.notice(
                Level::Warn,
                format!("could not save it to your config: {error:#}"),
            );
        }
    }

    /// Draws this session's conversation again, the scrollback wiped first; `false` when it could not be read.
    async fn redraw(&mut self) -> bool {
        let Some(ready) = &self.ready else {
            return false;
        };
        let history = match ready.session().history_so_far().await {
            Ok(history) => history,
            Err(_) => return false,
        };
        let mut calls = subagent_calls(ready, &ready.id).await;
        let view = &mut self.view;
        view.clear();
        view.replay_with(&history, &mut calls);
        true
    }

    /// `/theme`: lists the themes, or switches to one and saves it as yours.
    fn switch_theme(&mut self, name: &str) {
        if name.is_empty() {
            let current = theme::name();
            for (name, about) in self.theme_choices() {
                let mark = if name == current { "● " } else { "  " };
                self.view
                    .notice(Level::Info, format!("{mark}{name:<12}{about}"));
            }
            return;
        }
        match self.themes.resolve(Some(name)) {
            Err(problem) => self.view.notice(Level::Warn, problem),
            Ok((colours, name)) => {
                theme::set(colours, &name);
                let saved = self
                    .ready
                    .as_ref()
                    .map(|ready| crate::paths::save_theme(&ready.config_path, &name));
                self.view.notice(
                    Level::Info,
                    format!("theme {name}, from here on and in new sessions"),
                );
                if let Some(Err(error)) = saved {
                    self.view.notice(
                        Level::Warn,
                        format!("could not save it to your config: {error:#}"),
                    );
                }
            }
        }
    }

    /// What `/effort` completes to: `default` (naming the level it is), then the model's levels.
    fn effort_choices(&self) -> Vec<(String, String)> {
        let default = self.default_effort().map(|effort| {
            (
                "default".to_owned(),
                format!("the model's default: {}", effort_label(Some(effort))),
            )
        });
        default
            .into_iter()
            .chain(
                self.efforts()
                    .into_iter()
                    .map(|(effort, about)| (effort_label(Some(effort)), about)),
            )
            .collect()
    }

    /// Records in the session the model and effort it runs on, when it has not recorded them yet or they changed
    /// (a flag, a model no longer on the plan), so it keeps them whatever the defaults are later.
    async fn pin(&mut self) {
        let Some(ready) = &self.ready else { return };
        let status = ready.session().status();
        if status.session_model.as_deref() != Some(self.model.as_str())
            && let Err(error) = ready.session().set_model(self.model.clone()).await
        {
            self.view
                .notice(Level::Warn, format!("could not record the model: {error}"));
        }
        if let Some(effort) = self.effort
            && status.session_reasoning != Some(effort)
            && let Err(error) = ready.session().set_reasoning(effort).await
        {
            self.view
                .notice(Level::Warn, format!("could not record the effort: {error}"));
        }
    }

    /// The palette over everything (Ctrl-K), or narrowed to one kind of it.
    fn open_everything(&mut self, narrowed: Option<&str>) {
        let mut entries = Vec::new();
        let current = self.ready.as_ref().map(|ready| ready.id.clone());
        for session in &self.sessions {
            let mut facts = ago(session.updated);
            if current.as_ref() == Some(&session.id) {
                facts.push_str(" · current");
            }
            entries.push(
                listing::Entry::new(
                    "sessions",
                    session
                        .label
                        .clone()
                        .unwrap_or_else(|| session.id.to_string()),
                    session.id.to_string(),
                )
                .facts(facts)
                .run(listing::Act::Resume(session.id.to_string())),
            );
        }
        if let Some(ready) = &self.ready {
            for model in &ready.models {
                let now = model.slug == self.model;
                entries.push(
                    listing::Entry::new("models", model.slug.clone(), "")
                        .facts(if now { "now" } else { "" })
                        .run(listing::Act::Model(model.slug.clone())),
                );
            }
            for skill in ready.skills.for_user() {
                entries.push(
                    listing::Entry::new("skills", skill.name.clone(), skill.description.clone())
                        .run(listing::Act::Insert(format!("/skill:{} ", skill.name))),
                );
            }
            for server in &ready.servers {
                let (_, _, words) = mcp::state(server);
                entries.push(
                    listing::Entry::new("servers", server.name.clone(), words)
                        .run(listing::Act::Command("/mcp".into())),
                );
            }
        }
        for (name, argument, about) in COMMANDS {
            let act = match argument.is_empty() {
                true => listing::Act::Command((*name).to_owned()),
                false => listing::Act::Insert(format!("{name} ")),
            };
            entries.push(
                listing::Entry::new("commands", format!("{name} {argument}").trim_end(), *about)
                    .run(act),
            );
        }
        for (key, what) in listing::KEYS {
            entries.push(listing::Entry::new("keys", key, what));
        }
        self.listing = Some(listing::Listing::everything(entries, narrowed));
    }

    /// The session's state, a row each: what, and its value.
    fn status(&self) -> Vec<(String, String)> {
        let mut rows = vec![(
            "model".to_owned(),
            format!("{} · {} effort", self.model, self.effort_label()),
        )];
        match self.context {
            Some((used, Some(window))) => rows.push((
                "context".into(),
                format!(
                    "{}% · {} of {}",
                    used * 100 / u64::from(window).max(1),
                    tokens(used),
                    tokens(window.into())
                ),
            )),
            Some((used, None)) => rows.push(("context".into(), tokens(used))),
            None => {}
        }
        if let Some(ready) = &self.ready {
            rows.push(("session".into(), ready.id.to_string()));
            rows.push(("sandbox".into(), ready.sandbox.clone()));
            for path in &ready.files {
                rows.push(("instructions".into(), path.display().to_string()));
            }
            if !ready.skills.is_empty() {
                rows.push(("skills".into(), ready.skills.names().join(", ")));
            }
            rows.push(("plan".into(), ready.connection.label().into()));
            if matches!(ready.connection, Connection::ChatGpt(_)) {
                rows.push(("usage".into(), manifatura::auth::openai::USAGE_URL.into()));
            }
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::tasks::Task;
    use super::*;

    pub(super) fn loading_app() -> App {
        App::new(PathBuf::from("."), &test_options())
    }

    fn test_options() -> ChatOptions {
        ChatOptions {
            resume_latest: false,
            resume: None,
            model: Some("gpt-test".into()),
            effort: Some(Effort::High),
            default_model: None,
            default_effort: None,
            verbosity: Default::default(),
            rules: Default::default(),
            compat: Vec::new(),
            skill_dirs: Vec::new(),
            notices: Vec::new(),
            logs: false,
            mouse: false,
            themes: Default::default(),
            sidebar: false,
            context_window: None,
        }
    }

    #[tokio::test]
    async fn command_bar_is_centered_and_capped_on_wide_terminals() {
        let mut app = loading_app();
        app.input.insert_str("/");
        for (width, left, right) in [(80, 1, 78), (120, 4, 115), (200, 40, 159)] {
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            term.draw(|frame| app.draw_screen(frame)).unwrap();
            let screen = term.backend().buffer();
            assert_eq!(screen[(left, 1)].symbol(), "╭");
            assert_eq!(screen[(right, 1)].symbol(), "╮");
        }
    }

    #[tokio::test]
    async fn queued_startup_turn_uses_connected_tools_in_its_original_session() {
        use crate::mcp::{Entry, Started, Status};
        use manifatura::{
            Agent, Runtime, Store, Tool, store::JsonlStore, testing::ScriptedProvider,
        };
        use serde_json::json;

        for resumed in [false, true] {
            for deferred in [false, true] {
                let dir =
                    std::env::temp_dir().join(format!("rho-startup-tools-{}", SessionId::new()));
                let store = Arc::new(JsonlStore::new(dir.join("sessions")).unwrap());
                let mut options = test_options();
                options.model = Some("openai/custom-model".into());
                options.rules.allow.push("mcp__lookup__*".into());
                if resumed {
                    let id = SessionId::new();
                    Runtime::builder()
                        .store(store.clone())
                        .build()
                        .session(&Agent::new("").name("rho"), id.clone())
                        .set_label("Saved conversation")
                        .await
                        .unwrap();
                    options.resume = Some(id.to_string());
                }
                let mut app = App::new(dir.clone(), &options);
                let mut ready = crate::agent::prepare(
                    dir.clone(),
                    store.clone(),
                    options,
                    vec![
                        ("lookup".into(), Entry::default()),
                        ("slow".into(), Entry::default()),
                    ],
                    Ok(Connection::ApiKey {
                        key: "unused".into(),
                        environment: false,
                    }),
                )
                .await
                .unwrap();
                let id = ready.id.clone();
                let provider = if deferred {
                    ScriptedProvider::new()
                        .call("find_tools", json!({"query":"lookup"}))
                        .call("run_tool", json!({"name":"lookup__read", "input":{}}))
                } else {
                    ScriptedProvider::new().call("lookup__read", json!({}))
                }
                .text("done")
                .text("reconnected")
                .text("disabled");
                ready.runtime = Runtime::builder()
                    .store(store.clone())
                    .env(ready.env.clone())
                    .provider(provider.clone())
                    .build();
                // Only the conversation should call the scripted provider, not the background titler.
                app.named.insert(id.clone());
                app.input.insert_str("use lookup");
                app.key(KeyEvent::from(KeyCode::Enter)).await;
                app.ready(ready).await.unwrap();
                let tool = Tool::new("lookup__read", "lookup")
                    .run_json(json!({"type":"object"}), |_, _| async {
                        Ok("lookup succeeded")
                    })
                    .with_remote_origin("lookup", "read")
                    .with_deferred(deferred);
                app.set_status(
                    "lookup",
                    Status::Connected(Started {
                        tools: vec![tool.clone()],
                        instructions: Some("Search lookup before answering.".into()),
                    }),
                );
                app.send_pending().await;
                assert!(provider.requests().is_empty());
                // Exercise both the unchanged first session and browsing away before delivery.
                let other = if deferred {
                    app.new_session();
                    Some(app.ready.as_ref().unwrap().id.clone())
                } else {
                    None
                };
                app.set_status("slow", Status::Failed("timed out".into()));
                app.send_pending().await;
                app.send_pending().await;
                let ready = app.ready.as_ref().unwrap();
                assert_eq!(ready.id, id);
                let history =
                    tokio::time::timeout(Duration::from_secs(10), ready.session().history())
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(
                    history.iter().filter(|m| m.text() == "use lookup").count(),
                    1
                );
                let requests = provider.requests();
                assert_eq!(requests.len(), if deferred { 3 } else { 2 });
                assert!(requests[0].system.contains("## MCP server \"lookup\""));
                assert!(
                    requests[0]
                        .system
                        .contains("Search lookup before answering.")
                );
                let offered = |name| requests[0].tools.iter().any(|t| t.name == name);
                assert_eq!(offered("lookup__read"), !deferred);
                assert_eq!(offered("find_tools") && offered("run_tool"), deferred);
                assert!(requests.last().unwrap().messages.iter().flat_map(|m| &m.content).any(|c|
                    matches!(c, manifatura::Content::ToolResult { output, is_error: false, .. } if output == "lookup succeeded")
                ));
                if let Some(other) = other {
                    assert!(store.load(&other).await.unwrap().is_empty());
                }

                // Keep the same live session handle: replacing the template alone isn't enough.
                let session = ready.session();
                app.set_status(
                    "lookup",
                    Status::Connected(Started {
                        tools: vec![tool],
                        instructions: Some("Use the new lookup workflow.".into()),
                    }),
                );
                session
                    .prompt("check again")
                    .await
                    .unwrap()
                    .wait()
                    .await
                    .unwrap();
                app.set_status("lookup", Status::Disabled);
                session
                    .prompt("check offline")
                    .await
                    .unwrap()
                    .wait()
                    .await
                    .unwrap();

                let requests = provider.requests();
                let reconnected = &requests[requests.len() - 2];
                assert!(reconnected.system.contains("Use the new lookup workflow."));
                assert!(
                    !reconnected
                        .system
                        .contains("Search lookup before answering.")
                );
                let disabled = requests.last().unwrap();
                assert!(!disabled.system.contains("# MCP server guidance"));
                assert!(!disabled.tools.iter().any(|t| t.name == "lookup__read"));
                assert!(!disabled.tools.iter().any(|t| t.name == "find_tools"));
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn startup_allows_session_switches_but_blocks_agent_turns() {
        use crate::mcp::{Entry, Status};
        use manifatura::store::JsonlStore;
        use tokio::sync::oneshot;

        let dir = std::env::temp_dir().join(format!("rho-startup-{}", SessionId::new()));
        let store = Arc::new(JsonlStore::new(dir.join("sessions")).unwrap());
        let agents = dir.join(crate::agent::PROJECT_AGENTS);
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("startup-review.md"),
            "---\nname: startup-review\ndescription: Reviews changes.\n---\nReview changes.\n",
        )
        .unwrap();
        let mut options = test_options();
        options.model = Some("openai/custom-model".into());
        let mut app = App::new(dir.clone(), &options);
        let (finish, waiting) = oneshot::channel();
        let task = app.opening_mcp.spawn(async { waiting.await.unwrap() });
        app.opening_servers.insert(task.id(), ("slow".into(), task));
        let prepared = crate::agent::prepare(
            dir.clone(),
            store,
            options,
            vec![("slow".into(), Entry::default())],
            Ok(Connection::ApiKey {
                key: "not-a-real-key".into(),
                environment: false,
            }),
        )
        .await
        .unwrap();
        let from_menu = SessionId::from("menu-session");
        let from_palette = SessionId::from("palette-session");
        for id in [&from_menu, &from_palette] {
            let saved = prepared.runtime.session(&prepared.agent, id.clone());
            saved.set_label(id.as_str()).await.unwrap();
        }
        // Seed history separately so the test never sends a real provider request.
        let offline = manifatura::Runtime::builder()
            .store(prepared.store.clone())
            .provider(crate::provider::Router::default())
            .build();
        let _ = offline
            .session(
                &manifatura::Agent::new("").name("rho"),
                from_palette.clone(),
            )
            .prompt("saved question")
            .await
            .unwrap()
            .wait()
            .await;
        app.ready(prepared).await.unwrap();
        assert!(app.opening_workspace());
        assert!(matches!(
            app.server("slow").unwrap().status,
            Status::Starting
        ));

        let enter = KeyEvent::from(KeyCode::Enter);
        app.input.insert_str("/sessions");
        app.key(enter).await;
        assert!(app.resume_pick.is_some());
        app.resume_query = from_menu.to_string();
        app.key(enter).await;
        assert_eq!(app.ready.as_ref().unwrap().id, from_menu);

        app.key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL))
            .await;
        assert!(app.listing.is_some());
        for ch in from_palette.as_str().chars() {
            app.key(KeyEvent::from(KeyCode::Char(ch))).await;
        }
        app.key(enter).await;
        assert_eq!(app.ready.as_ref().unwrap().id, from_palette);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        let screen = |term: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
                      app: &mut App| {
            term.draw(|frame| app.draw_screen(frame)).unwrap();
            term.backend().to_string()
        };
        let before = screen(&mut term, &mut app);
        assert!(before.contains("saved question"));
        assert!(before.contains("Opening workspace"));

        app.input.insert_str("/startup-review draft task");
        app.key(enter).await;
        assert!(app.text().is_empty());
        assert!(app.exploring.is_none());

        app.input = composer();
        app.input.insert_str("unfinished draft");
        app.key(KeyEvent::from(KeyCode::Left)).await;
        app.key(enter).await;
        assert_eq!(app.text(), "unfinished draft");
        assert_eq!(
            app.pending_message,
            Some((
                Some(from_palette.clone()),
                "/startup-review draft task".into()
            ))
        );
        assert!(app.abort.is_none());
        assert!(app.history.iter().all(|entry| entry != "unfinished draft"));

        assert!(
            finish
                .send(Status::Failed("slow server failed".into()))
                .is_ok()
        );
        let done = app.opening_mcp.join_next_with_id().await.unwrap();
        app.initial_mcp_finished(done);
        assert!(!app.opening_workspace());
        assert!(app.can_send().await);
        assert_eq!(app.ready.as_ref().unwrap().id, from_palette);
        assert!(app.abort.is_none());
        let after = screen(&mut term, &mut app);
        assert!(after.contains("saved question"));
        assert!(after.contains("slow server failed"));
        assert!(!after.contains("Opening workspace"));
        assert!(matches!(
            app.server("slow").unwrap().status,
            Status::Failed(_)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn explicit_api_model_works_without_loading_the_inventory() {
        use manifatura::store::JsonlStore;
        let dir = std::env::temp_dir().join(format!("rho-explicit-{}", SessionId::new()));
        let store = Arc::new(JsonlStore::new(dir.join("sessions")).unwrap());
        let mut options = test_options();
        options.model = Some("openai/custom-model".into());
        let connection = Connection::ApiKey {
            key: "not-a-real-key".into(),
            environment: false,
        };
        let mut app = App::new(dir.clone(), &options);
        let prepared = crate::agent::prepare(dir.clone(), store, options, vec![], Ok(connection))
            .await
            .unwrap();
        app.ready(prepared).await.unwrap();
        assert!(app.can_send().await);
        assert_eq!(app.model, "openai/custom-model");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn offline_resume_keeps_history_and_an_unsent_draft() {
        use manifatura::{Agent, Runtime, store::JsonlStore};
        let id = SessionId::new();
        let dir = std::env::temp_dir().join(format!("rho-offline-{id}"));
        let store = Arc::new(JsonlStore::new(dir.join("sessions")).unwrap());
        let rt = Runtime::builder()
            .store(store.clone())
            .provider(crate::provider::Router::default())
            .build();
        let session = rt.session(&Agent::new("").name("rho"), id.clone());
        session.set_model("legacy-model").await.unwrap();
        // A turn made with no route still records the user message.
        let _ = session
            .prompt("an earlier question")
            .await
            .unwrap()
            .wait()
            .await;
        let mut options = test_options();
        options.model = None;
        options.resume = Some(id.to_string());
        let mut app = App::new(dir.clone(), &options);
        let prepared = crate::agent::prepare(
            dir.clone(),
            store,
            options,
            vec![],
            Ok(Connection::Disconnected),
        )
        .await
        .unwrap();
        assert!(
            prepared
                .history
                .iter()
                .any(|m| m.text() == "an earlier question")
        );
        app.ready(prepared).await.unwrap();
        assert_eq!(app.model, "openai/legacy-model");
        app.input.insert_str("my draft");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await;
        assert!(app.connect.is_some());
        app.input(Input::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)))
            .await;
        assert_eq!(app.text(), "my draft");
        assert!(app.history.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn request(name: &str, input: serde_json::Value) -> manifatura::kit::Request {
        let call = manifatura::ToolCall {
            id: "r".into(),
            name: name.into(),
            input,
        };
        manifatura::kit::Request::new(SessionId::from("s"), call)
    }

    #[tokio::test]
    async fn startup_holds_one_message_and_approval_preserves_the_next_draft() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let mut app = loading_app();
        app.input(Input::Paste("draft\r\nsecond line".into())).await;
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await;
        assert_eq!(
            app.pending_message,
            Some((None, "draft\nsecond line".into()))
        );
        assert!(app.text().is_empty());
        app.input(Input::Paste("another draft".into())).await;
        app.key(KeyEvent::from(KeyCode::Enter)).await;
        assert_eq!(app.text(), "another draft");
        assert!(app.history.is_empty());

        let input =
            serde_json::json!({"cmd": "npm install", "sandbox_permissions": "require_escalated"});
        app.approval(ApprovalEvent::Requested(
            request("exec_command", input).remember("exec_command(npm install)"),
        ));
        for (width, height) in [(80, 24), (60, 16)] {
            let backend = TestBackend::new(width, height);
            let mut term = Terminal::with_options(
                backend,
                TerminalOptions {
                    viewport: Viewport::Inline(height / 2),
                },
            )
            .unwrap();
            term.draw(|f| app.draw(f)).unwrap();
            let rendered = term.backend().to_string();
            for label in [
                "outside the sandbox?",
                "npm install",
                "› y Allow once",
                "n Deny",
            ] {
                assert!(rendered.contains(label), "{rendered}");
            }
            assert!(!rendered.contains("second line"));
        }
        // Answered elsewhere (another client): the question goes away.
        let id = app.asks[0].id().to_owned();
        app.approval(ApprovalEvent::Answered {
            id,
            session: SessionId::from("s"),
            answer: Answer::Allow,
        });
        assert!(app.asks.is_empty());
        assert_eq!(app.text(), "another draft");
    }

    #[tokio::test]
    async fn prompt_and_footer_stay_at_the_bottom_as_input_grows() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let mut app = loading_app();
        for (width, height) in [(80, 24), (60, 16), (100, 32)] {
            for draft in ["/", "first line\nsecond line", "wrap ".repeat(22).as_str()] {
                app.input = composer();
                app.input.insert_str(draft);
                let rows = app.pane_height(width, height);
                let area = Rect::new(0, height - rows, width, rows);
                let mut term = Terminal::with_options(
                    TestBackend::new(width, height),
                    TerminalOptions {
                        viewport: Viewport::Fixed(area),
                    },
                )
                .unwrap();
                term.draw(|f| app.draw(f)).unwrap();
                let buf = term.backend().buffer();
                assert_eq!(buf[(0, height - 2)].symbol(), " ");
                assert_eq!(
                    buf[(0, height - 1)].symbol(),
                    "g",
                    "the model in the footer"
                );
                if draft == "/" {
                    // The commands show in the command bar; the composer says so.
                    let margin = if width < 80 { 1 } else { 2 };
                    assert_eq!(buf[(margin, height - 3)].symbol(), "›");
                    assert!(term.backend().to_string().contains("command bar above"));
                }
            }
        }
        app.input = composer();
        app.input.insert_str("/st");
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        assert!(app.completions().is_empty());
        assert_eq!(app.text(), "/st");
        app.history.push("earlier question".into());
        app.browse(-1);
        app.browse(1);
        assert_eq!(app.text(), "/st");
    }

    #[test]
    fn a_sent_message_is_a_you_block_its_lines_under_the_first() {
        let rows = Item::User("short\n12345678901".into()).lines(15);
        let text: Vec<String> = rows
            .iter()
            .map(|r| r.to_string().trim_end().to_owned())
            .collect();
        assert_eq!(
            text,
            [
                "",
                "▎",
                "▎ you  short",
                "▎      12345678",
                "▎      901",
                "▎"
            ]
        );
        // The edge is rho's colour, and the fill runs to the right edge.
        assert_eq!(rows[1].spans[0].style.fg, Some(theme::theme().accent));
        for row in &rows[1..] {
            assert_eq!(row.width(), 15);
            assert!(
                row.spans
                    .iter()
                    .all(|s| s.style.bg == Some(theme::theme().band))
            );
        }
    }

    #[tokio::test]
    async fn at_opens_a_file_picker_and_escape_keeps_the_draft() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = loading_app();
        app.input(Input::Paste("Compare\nthe @".into())).await;
        let mut term = Terminal::new(TestBackend::new(70, 12)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        assert!(term.backend().to_string().contains("Type a file name"));
        app.input(Input::Key(KeyEvent::from(KeyCode::Esc))).await;
        term.draw(|f| app.draw(f)).unwrap();
        assert!(!term.backend().to_string().contains("Type a file name"));
        assert_eq!(app.text(), "Compare\nthe @");
    }

    #[tokio::test]
    async fn a_subagent_shows_in_the_agents_strip_and_the_task_list() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut app = loading_app();
        app.children.push(Child {
            doing: String::new(),
            id: SessionId::from("s.explore-1"),
            status: Default::default(),
            agent: "explore".into(),
            label: "where is the approval prompt drawn?".into(),
            started: std::time::Instant::now(),
            finished: None,
        });
        let mut term = Terminal::new(TestBackend::new(100, 12)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let screen = term.backend().to_string();
        assert!(screen.contains("1 in background"), "{screen}");
        assert!(screen.contains("← → agents · ↓ list"), "{screen}");
        // The strip over the composer: this session, then the subagent and what it does.
        assert!(
            screen.contains("● main") && screen.contains("this session"),
            "{screen}"
        );
        assert!(
            screen.contains("⠋ explore") && screen.contains("where is the approval"),
            "{screen}"
        );

        // A click on the footer's label opens the panel, and one again closes it.
        let button = app.tasks_button.expect("drawn");
        let click = |x, y| {
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            })
        };
        app.input(click(button.x, button.y)).await;
        assert!(app.tasks.is_some());
        app.input(click(button.x, button.y)).await;
        assert!(app.tasks.is_none());

        // ↓ on the empty composer selects in the strip: ↓ again moves to the subagent, t opens the task list.
        app.input(Input::Key(KeyEvent::from(KeyCode::Down))).await;
        assert_eq!(app.strip, Some(0));
        app.input(Input::Key(KeyEvent::from(KeyCode::Down))).await;
        assert_eq!(app.strip, Some(1));
        term.draw(|f| app.draw(f)).unwrap();
        assert!(term.backend().to_string().contains("⠋ explore"));
        app.input(Input::Key(KeyEvent::from(KeyCode::Char('t'))))
            .await;
        assert!(app.strip.is_none());
        term.draw(|f| app.draw_screen(f)).unwrap();
        let screen = term.backend().to_string();
        assert!(
            screen.contains("tasks") && screen.contains("RUNNING"),
            "{screen}"
        );
        assert!(
            screen.contains("explore") && screen.contains("running"),
            "{screen}"
        );
        assert_eq!(app.task_rows.len(), 1);
        app.children[0].finished = Some((
            app.children[0].started + std::time::Duration::from_secs(40),
            manifatura::Outcome::Completed,
        ));
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert!(term.backend().to_string().contains("done in 40s"));
        app.input(Input::Key(KeyEvent::from(KeyCode::Esc))).await;
        assert!(app.tasks.is_none());
        // Finished, it leaves the strip and ← →; the task list keeps it, and ↓ opens that.
        term.draw(|f| app.draw(f)).unwrap();
        let screen = term.backend().to_string();
        assert!(
            !screen.contains("● main") && !screen.contains("explore"),
            "{screen}"
        );
        assert!(!app.has_agents() && app.strip_rows() == 0);
        app.input(Input::Key(KeyEvent::from(KeyCode::Down))).await;
        assert!(app.tasks.is_some() && app.strip.is_none());
    }

    #[test]
    fn a_subagent_shows_beside_the_session_on_a_wide_screen() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = loading_app();
        let mut main = View::new();
        main.push(Item::answer("the session's own answer"));
        let mut child = View::new();
        child.push(Item::answer("what the subagent found"));
        app.view = child;
        app.stashed = Some(main);
        app.viewing = Some(0);
        let mut term = Terminal::new(TestBackend::new(200, 16)).unwrap();
        term.draw(|f| app.draw_screen(f)).unwrap();
        let screen = term.backend().to_string();
        let row = screen
            .lines()
            .find(|l| l.contains("the session's own answer"))
            .unwrap_or_else(|| panic!("the session on the left: {screen}"));
        assert!(row.contains('│') && row.find("session's").unwrap() < row.find('│').unwrap());
        assert!(screen.contains("what the subagent found"), "{screen}");
        // Narrow, the subagent takes the screen.
        let mut term = Terminal::new(TestBackend::new(120, 16)).unwrap();
        term.draw(|f| app.draw_screen(f)).unwrap();
        let screen = term.backend().to_string();
        assert!(!screen.contains("the session's own answer"), "{screen}");
    }

    #[test]
    fn sidebar_and_footer_show_the_focused_sessions_model() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = loading_app();
        app.sidebar = true;
        let mut status = manifatura::SessionStatus::default();
        status.model = Some("openai/gpt-6-luna".into());
        status.reasoning = Some(Effort::Low);
        app.children.push(Child {
            status,
            id: SessionId::from("s.explore-1"),
            agent: "explore".into(),
            label: String::new(),
            started: std::time::Instant::now(),
            doing: String::new(),
            finished: None,
        });
        let mut term = Terminal::new(TestBackend::new(110, 16)).unwrap();
        for (target, model) in [(Some(0), "openai/gpt-6-luna"), (None, "gpt-test")] {
            app.viewing = target;
            term.draw(|f| app.draw_screen(f)).unwrap();
            let screen = term.backend().to_string();
            assert_eq!(screen.matches(model).count(), 2, "{screen}");
        }
    }

    #[test]
    fn composer_paints_to_pane_edges_without_moving_the_input() {
        use ratatui::{Terminal, backend::TestBackend, style::Color};
        let mut app = loading_app();
        app.input.insert_str("draft");
        for (width, sidebar) in [(64, false), (120, false), (120, true)] {
            app.sidebar = sidebar;
            let height = 20;
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            let sentinel = Color::Rgb(12, 34, 56);
            term.draw(|f| {
                for cell in &mut f.buffer_mut().content {
                    cell.set_bg(sentinel);
                }
                app.draw_screen(f);
            })
            .unwrap();
            let buf = term.backend().buffer();
            let margin =
                layout::conversation_area(ratatui::layout::Rect::new(0, 0, width, height)).x;
            let y = (0..height)
                .find(|&y| buf[(margin, y)].symbol() == "›")
                .unwrap();
            let right = if sidebar {
                (margin + 2..width)
                    .find(|&x| buf[(x, y)].symbol() == "│")
                    .unwrap()
            } else {
                width
            };
            assert_eq!(buf[(margin + 2, y)].symbol(), "d");
            for row in y - 1..=y + 1 {
                assert_eq!(buf[(0, row)].bg, theme::theme().band);
                assert_eq!(buf[(right - 1, row)].bg, theme::theme().band);
            }
            assert_eq!(right, if sidebar { width - 36 } else { width });
        }
    }

    #[test]
    fn the_sidebar_fills_the_screen_height_on_both_sides_of_the_breakpoint() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = loading_app();
        app.context = Some((100_000, Some(400_000)));
        app.view.apply(&Event::ActionStarted {
            turn: "t".into(),
            call_id: "1".into(),
            name: "update_plan".into(),
            input: serde_json::json!({"plan": [
                {"step": "Read", "status": "completed"},
                {"step": "Fix", "status": "in_progress"}
            ]}),
        });
        let draw = |app: &mut App, width: u16| {
            let mut term = Terminal::new(TestBackend::new(width, 20)).unwrap();
            term.draw(|f| app.draw_screen(f)).unwrap();
            if app.sidebar {
                for y in 0..20 {
                    assert_eq!(term.backend().buffer()[(width - 36, y)].symbol(), "│");
                }
            }
            term.backend().to_string()
        };
        assert!(!draw(&mut app, 120).contains("SESSION"));
        app.sidebar = true;
        for width in [99, 100] {
            let screen = draw(&mut app, width);
            for text in ["SESSION", "gpt-test · high", "25%", "PLAN 1/2", "● Fix"] {
                assert!(screen.contains(text), "{text}: {screen}");
            }
        }
    }

    #[test]
    fn a_filling_window_turns_the_context_share_yellow_then_red() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut app = loading_app();
        let colour = |app: &mut App| {
            let mut term = Terminal::new(TestBackend::new(100, 8)).unwrap();
            term.draw(|f| app.draw(f)).unwrap();
            let buffer = term.backend().buffer().clone();
            let row = buffer.area.height - 1;
            let text: String = (0..buffer.area.width)
                .map(|x| buffer[(x, row)].symbol())
                .collect();
            let at = text.find("% context").expect(&text);
            let x = text[..at].chars().count() as u16 - 1;
            buffer[(x, row)].fg
        };
        let theme = theme::theme();
        app.context = Some((100_000, Some(272_000)));
        assert_eq!(colour(&mut app), theme.ok);
        app.context = Some((230_000, Some(272_000)));
        assert_eq!(colour(&mut app), theme.warn);
        app.context = Some((262_000, Some(272_000)));
        assert_eq!(colour(&mut app), theme.error);
    }

    #[tokio::test]
    async fn the_arrows_go_through_what_was_sent_even_past_a_command() {
        let mut app = loading_app();
        app.history = vec!["first".into(), "/sessions".into(), "last".into()];
        let up = || KeyEvent::from(KeyCode::Up);
        app.key(up()).await;
        app.key(up()).await;
        assert_eq!(app.text(), "/sessions");
        assert!(
            app.completions().is_empty(),
            "a recalled command lists nothing"
        );
        app.key(up()).await;
        assert_eq!(app.text(), "first");
        app.key(KeyEvent::from(KeyCode::Down)).await;
        assert_eq!(app.text(), "/sessions");
    }

    #[test]
    fn enter_on_a_subagent_asks_to_show_it() {
        let mut app = loading_app();
        let now = std::time::Instant::now();
        for (agent, ago) in [("explore", 10), ("review", 0)] {
            app.children.push(Child {
                doing: String::new(),
                id: SessionId::from(format!("s.{agent}")),
                status: Default::default(),
                agent: agent.into(),
                label: String::new(),
                started: now - std::time::Duration::from_secs(ago),
                finished: None,
            });
        }
        // The newest first: review, then explore.
        app.tasks = Some(Tasks::default());
        assert_eq!(
            app.tasks_key(KeyEvent::from(KeyCode::Down)),
            Action::Nothing
        );
        assert_eq!(
            app.tasks_key(KeyEvent::from(KeyCode::Enter)),
            Action::Focus(0)
        );
        assert_eq!(app.tasks_click(0), Action::Focus(1));
        assert_eq!(app.tasks_key(KeyEvent::from(KeyCode::Esc)), Action::Close);
    }

    #[test]
    fn running_subagents_come_first_then_the_last_to_finish() {
        use std::time::Duration;

        let mut app = loading_app();
        let now = std::time::Instant::now();
        let secs = Duration::from_secs;
        // Eight subagents, started a minute apart; the even ones have finished, the later started the sooner.
        for i in 0..8u64 {
            let started = now - secs(600 - i * 60);
            app.children.push(Child {
                doing: String::new(),
                id: SessionId::from(format!("s.{i}")),
                status: Default::default(),
                agent: format!("a{i}"),
                label: String::new(),
                started,
                finished: (i % 2 == 0)
                    .then(|| (now - secs(10 + i * 10), manifatura::Outcome::Completed)),
            });
        }
        app.children.push(Child {
            doing: String::new(),
            id: SessionId::from("s.8"),
            status: Default::default(),
            agent: "a8".into(),
            label: String::new(),
            started: now - secs(700),
            finished: Some((now - secs(1), manifatura::Outcome::Aborted)),
        });
        // Running, newest first: 7 5 3 1; finished, the last to end first: 8 0 2 4 6.
        assert_eq!(app.subagent_order(), [7, 5, 3, 1, 8, 0, 2, 4, 6]);

        // Five finished all show; one more would not be worth a row of its own either.
        assert_eq!(app.panel_list(false).len(), 9);
        for i in 9..11 {
            app.children.push(Child {
                doing: String::new(),
                id: SessionId::from(format!("s.{i}")),
                status: Default::default(),
                agent: format!("a{i}"),
                label: String::new(),
                started: now,
                finished: Some((now, manifatura::Outcome::Completed)),
            });
        }
        let shown = app.panel_list(false);
        assert_eq!(shown.len(), 4 + 5 + 1, "{shown:?}");
        assert_eq!(shown[9], Task::Earlier(2));
        assert_eq!(app.panel_list(true).len(), 11);

        // Enter on the row shows the rest.
        app.tasks = Some(Tasks {
            selected: 9,
            ..Tasks::default()
        });
        assert_eq!(
            app.tasks_key(KeyEvent::from(KeyCode::Enter)),
            Action::Nothing
        );
        assert!(app.tasks.as_ref().unwrap().earlier);
    }

    #[tokio::test]
    async fn file_selection_replaces_only_the_active_mention() {
        use ratatui_textarea::CursorMove;
        use std::fs;

        let root = std::env::temp_dir().join(format!("rho-file-picker-{}", std::process::id()));
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        for name in [
            "docs/report one.md",
            "docs/report two.md",
            "report.tmp",
            ".git/report",
        ] {
            fs::write(root.join(name), "").unwrap();
        }
        fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
        let mut app = loading_app();
        app.files = files::FilePicker::new(root.clone());
        app.input(Input::Paste("@previous\nRésumé @rpt with me".into()))
            .await;
        app.input.move_cursor(CursorMove::Jump(1, 9));
        app.input(Input::Key(KeyEvent::from(KeyCode::Left))).await;
        assert!(app.files.searching());
        app.files.receive().await;
        let mut matches = app.files.matches.clone();
        matches.sort();
        assert_eq!(matches, ["docs/report one.md", "docs/report two.md"]);
        let chosen = app.files.matches[1].clone();
        app.input(Input::Key(KeyEvent::from(KeyCode::Down))).await;
        app.input(Input::Key(KeyEvent::from(KeyCode::Enter))).await;
        assert_eq!(
            app.text(),
            format!("@previous\nRésumé \"{chosen}\" with me")
        );
        assert!(!app.files.active());
        assert!(app.history.is_empty());
        app.input(Input::Paste("and ".into())).await;
        assert!(app.text().ends_with("and with me"));
        app.input(Input::Key(KeyEvent::from(KeyCode::End))).await;
        app.input(Input::Paste(" dev@example.org".into())).await;
        assert!(!app.files.active());
        app.input(Input::Paste(" @zzz".into())).await;
        app.input(Input::Paste("q".into())).await;
        app.files.receive().await;
        assert_eq!(app.files.hint(), Some("No matching files"));
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn picker_scrolls_to_the_selection_and_escape_restores_input() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut app = loading_app();
        app.sessions = (0..12)
            .map(|i| {
                let mut session =
                    SessionMeta::new(SessionId::from(format!("session-{i:02}").as_str()));
                session.label = (i == 11).then(|| "Fix the login redirect".into());
                session
            })
            .collect();
        app.resume_pick = Some(0);
        for _ in 0..20 {
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                .await;
        }
        let mut term = Terminal::new(TestBackend::new(60, 10)).unwrap();
        term.draw(|f| app.draw_screen(f)).unwrap();
        let rendered = term.backend().to_string();
        assert!(
            rendered.contains("Fix the login redirect")
                && rendered.contains("session-10")
                && !rendered.contains("session-00"),
            "{rendered}"
        );
        app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await;
        assert_eq!(app.resume_pick, Some(10));
        // Ctrl-D asks first, and any key but Enter or y keeps the session.
        app.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        let rendered = term.backend().to_string();
        assert!(rendered.contains("session-10"), "{rendered}");
        assert!(rendered.contains("Enter/y Delete"), "{rendered}");
        assert_eq!(rendered.matches("Keep it").count(), 1, "{rendered}");
        assert!(app.bar_lines(60, 10).is_none());
        let buffer = term.backend().buffer();
        let delete_key = buffer
            .content()
            .windows(7)
            .find(|cells| cells.iter().map(|cell| cell.symbol()).collect::<String>() == "Enter/y")
            .expect("delete shortcut");
        assert_eq!(delete_key[0].bg, theme::theme().select);
        app.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
            .await;
        assert!(!app.resume_delete && app.sessions.len() == 12);
        assert_eq!(app.resume_pick, Some(10));
        app.input(Input::Paste("ignored in picker".into())).await;
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        assert_eq!(app.resume_pick, None);
        assert!(app.text().is_empty());
    }

    #[tokio::test]
    async fn sessions_picker_starts_fresh_only_when_deleting_the_current_session() {
        use manifatura::{Store, store::JsonlStore};

        let dir = std::env::temp_dir().join(format!("rho-delete-{}", SessionId::new()));
        let store = Arc::new(JsonlStore::new(dir.join("sessions")).unwrap());
        let options = test_options();
        let mut app = App::new(dir.clone(), &options);
        let prepared = crate::agent::prepare(
            dir.clone(),
            store.clone(),
            options,
            vec![],
            Ok(Connection::Disconnected),
        )
        .await
        .unwrap();
        let current = prepared.session();
        let child = SessionId::from(format!("{}.agent-child", current.id()).as_str());
        let other = SessionId::from("other-session");
        for id in [&child, &other] {
            prepared
                .runtime
                .session(&prepared.agent, id.clone())
                .set_label("saved")
                .await
                .unwrap();
        }
        current.set_label("current topic").await.unwrap();
        app.ready(prepared).await.unwrap();
        app.view.push(Item::User("old conversation".into()));
        app.named.insert(current.id().clone());

        let delete = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        let confirm = KeyEvent::from(KeyCode::Enter);
        app.key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
            .await;
        app.resume_query = other.to_string();
        app.key(delete).await;
        assert!(app.resume_delete);
        app.key(confirm).await;
        assert_eq!(&app.ready.as_ref().unwrap().id, current.id());
        assert_eq!(app.resume_pick, Some(0));
        assert!(store.load(&other).await.unwrap().is_empty());

        app.command("/sessions").await;
        app.resume_query = current.id().to_string();
        app.key(delete).await;
        assert!(app.resume_delete);
        assert!(
            app.action_lines(80)
                .unwrap()
                .iter()
                .any(|line| line.to_string().contains("A new session will start."))
        );
        app.key(KeyEvent::from(KeyCode::Esc)).await;
        assert_eq!(&app.ready.as_ref().unwrap().id, current.id());
        assert!(!store.load(current.id()).await.unwrap().is_empty());

        app.key(delete).await;
        // A turn may start after the picker and confirmation were opened.
        app.abort = Some(Abort::new());
        app.key(confirm).await;
        assert_eq!(&app.ready.as_ref().unwrap().id, current.id());
        assert!(!store.load(current.id()).await.unwrap().is_empty());
        app.abort = None;

        app.key(delete).await;
        app.key(confirm).await;
        assert_ne!(&app.ready.as_ref().unwrap().id, current.id());
        assert_eq!(app.resume_pick, None);
        assert!(
            !app.view
                .take_committed()
                .iter()
                .any(|item| matches!(item, Item::User(_)))
        );
        // A title that finishes after deletion must not recreate the session.
        app.apply_title(current, "late title".into()).await;
        assert!(store.list().await.unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn commands_and_sessions_complete() {
        let names = |line: &str| -> Vec<String> {
            let levels: Vec<(String, String)> = efforts(&[], "m")
                .into_iter()
                .map(|(e, about)| (effort_label(Some(e)), about))
                .chain([("default".into(), String::new())])
                .collect();
            let themes = theme::Themes::default().choices();
            completions(
                line,
                &[],
                &[],
                &[("/effort", levels.clone()), ("/theme", themes)],
            )
            .into_iter()
            .map(|c| c.text)
            .collect()
        };
        assert_eq!(names("/re"), ["/rewind"]);
        assert_eq!(names("/s"), ["/sessions", "/status", "/skills", "/sidebar"]);
        assert_eq!(names("/theme l"), ["/theme light"]);
        assert_eq!(
            names("/"),
            COMMANDS
                .iter()
                .map(|(n, a, _)| if a.is_empty() {
                    n.to_string()
                } else {
                    format!("{n} ")
                })
                .collect::<Vec<_>>()
        );
        assert!(names("/sessions 01b").is_empty(), "it takes no id");
        assert!(names("hello").is_empty() && names("/kill 3").is_empty());
        assert!(
            completions("/new", &[], &[], &[])[0].runs
                && !completions("/kill", &[], &[], &[])[0].runs
        );
        assert_eq!(names("/effort o"), ["/effort off"]);
        assert_eq!(names("/effort m"), ["/effort medium"]);
    }

    #[test]
    fn skills_complete_as_skill_and_agents_as_commands() {
        let skill = |name: &str| {
            Skill::parse(&format!(
                "---\nname: {name}\ndescription: About {name}.\n---\nBody."
            ))
            .unwrap()
        };
        let skills = [skill("codebase-tour"), skill("status")];
        let agents = [
            ("explore".to_string(), "Answers one question.".to_string()),
            ("status".to_string(), "Shadowed by the command.".to_string()),
        ];
        let texts = |line: &str| -> Vec<String> {
            completions(line, &agents, &skills, &[])
                .into_iter()
                .map(|c| c.text)
                .collect()
        };
        assert_eq!(
            texts("/sk"),
            ["/skills", "/skill:codebase-tour ", "/skill:status "]
        );
        assert_eq!(texts("/ex"), ["/exit", "/explore "]);
        assert_eq!(texts("/qu"), ["/quit"]);
        assert_eq!(
            texts("/stat"),
            ["/status"],
            "the command wins over an agent"
        );
        let found = completions("/skill:c", &agents, &skills, &[]);
        assert!(!found[0].runs && found[0].about == "About codebase-tour.");
        assert_eq!(
            completions("/explore", &agents, &skills, &[])[0].label,
            "/explore <task>"
        );
    }
}
