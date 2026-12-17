//! The chat streams into a scrollable transcript above pinned controls. On exit, the transcript
//! goes into native scrollback. Approvals come from the agent's `Approvals` and are answered by id;
//! background commands come from its `Exec`.

mod approval;
mod block;
mod clipboard;
mod commands;
mod compose;
mod confirm;
mod facts;
mod files;
mod layout;
mod listing;
pub(crate) mod logs;
mod mcp;
mod models;
mod ops;
mod palette;
mod rewind;
mod row;
mod screen;
mod sessions;
mod sidebar;
mod skills;
mod tasks;
mod text;
pub(crate) mod theme;
mod view;

pub(crate) use view::{Verbosity, clip};

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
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
use manifatura::kit::task::Progress;
use manifatura::kit::{Answer, ApprovalEvent};
use manifatura::skills::Skill;
use manifatura::tools::exec::{ExecEvent, STDIN_TOOL};
use manifatura::{Abort, Effort, Event, Session, SessionId, SessionMeta};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui_textarea::{TextArea, WrapMode};
use tokio::sync::{broadcast, mpsc};
use tokio::task::{AbortHandle, Id, JoinSet};

use self::approval::Ask;
use self::commands::{COMMANDS, Completion, completions, is_command, verbosity_choices};
use self::confirm::Confirm;
use self::logs::{LogLine, Logs};
use self::mcp::McpPicker;
use self::mcp::lifecycle::{McpEvent, McpSignIn};
use self::models::ModelPicker;
use self::rewind::{Outcome, Restore, Rewind, rewind_points};
use self::screen::Transcript;
use self::skills::SkillsPicker;
use self::tasks::{Action, Child, Tasks};
use self::view::{Activity, Item, Level, View, agent_message, dim, tokens, typed};
use crate::agent::{
    ChatOptions, Prepared, ago, default_effort, effort_label, efforts, fit_effort, parse_effort,
    recent_sessions,
};
use crate::connect::{Action as ConnectAction, Dialog};
use crate::provider::{Access, Connection, Connections, Kind, Model, Server, qualified};

const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
const KEPT_LOG_LINES: usize = 200;
const MAX_COMPLETIONS: usize = 8;

/// The prompt that wakes the agent when a command it left in the background exits; the exec hook's note before
/// its first step says which command and how it ended.
const WAKE: &str = "A command you left running in the background has exited; the note says which. If the task \
                    depends on it, carry on; otherwise say in a line what happened.";

/// How many log lines the open panel shows.
const LOG_PANEL: usize = 10;
const LOG_BUTTON: &str = " logs ";

/// Screen and presentation options that belong to the terminal UI rather than agent setup.
#[derive(Clone, Debug, Default)]
pub(crate) struct UiOptions {
    /// Keep the log, behind a button on the screen.
    pub(crate) logs: bool,
    /// Take the mouse for clicks, which also takes the scroll wheel from the terminal.
    pub(crate) mouse: bool,
    /// Your themes, to switch between with `/theme`, and whether the sidebar starts open.
    pub(crate) themes: theme::Themes,
    pub(crate) sidebar: bool,
    /// How much of each call the scrollback shows.
    pub(crate) verbosity: Verbosity,
}

/// Everything the screen needs to start; the agent is set up once it is up.
pub(crate) struct Start {
    pub(crate) cwd: PathBuf,
    pub(crate) store: Arc<manifatura::store::JsonlStore>,
    pub(crate) options: ChatOptions,
    pub(crate) ui: UiOptions,
    /// The MCP servers to start beside it.
    pub(crate) mcp: Vec<(String, crate::mcp::Entry)>,
}

type TitleSuggestion = (Session, String);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupReadiness {
    LoadingWorkspace,
    WaitingForMcp,
    Ready,
}

enum PromptReadiness {
    Ready,
    Waiting(WaitReason),
    RequiresAction(RequiredAction),
}

struct Toast {
    text: String,
    expires: std::time::Instant,
}

enum WaitReason {
    Workspace,
    Mcp,
    Models,
    SignIn,
}

impl WaitReason {
    fn description(self) -> &'static str {
        match self {
            Self::Workspace => "Opening workspace",
            Self::Mcp => "Waiting for MCP servers",
            Self::Models => "Loading models",
            Self::SignIn => "Finish ChatGPT sign-in in your browser",
        }
    }
}

enum RequiredAction {
    Connect,
    SelectModel,
    RetryDiscovery,
    RetryAfterRewind,
    RetryAfterExploration,
    ReturnToSession,
}

/// One message held until its prerequisites are ready, never a queue of future turns.
#[derive(Debug, PartialEq, Eq)]
enum PendingMessage {
    /// The initial session is not known yet.
    AwaitingWorkspace(String),
    /// Send to this session even if the user switches while waiting.
    ForSession { id: SessionId, text: String },
}

/// A subagent shown in place of the session: which one, and the session's view and transcript set aside as they
/// are, which keep its events and show beside the subagent on a wide screen.
struct Focused {
    child: usize,
    session: View,
    transcript: Transcript,
}

/// What covers the composer and takes the keys: one at a time, so what is drawn is what is typed into.
enum Modal {
    Connect(Dialog),
    Confirm(Confirm),
    Sessions(sessions::SessionPicker),
    Rename(Box<TextArea<'static>>),
    Rewind(Rewind),
    Models(ModelPicker),
    Mcp(McpPicker),
    Skills(SkillsPicker),
    Listing(listing::Listing),
    Tasks(Tasks),
}

struct App {
    transcript: Transcript,
    /// The picker or dialog open, if any.
    modal: Option<Modal>,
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
    /// The approvals waiting, oldest first.
    asks: VecDeque<Ask>,
    /// Set by a first Ctrl-C with nothing to stop; a second one quits.
    armed: bool,
    tick: usize,
    toast: Option<Toast>,
    quit: bool,
    abort: Option<Abort>,
    /// The agent, once it is set up.
    ready: Option<Prepared>,
    /// Initial MCP connections block sending, but not access to the local session.
    opening_mcp: JoinSet<crate::mcp::Status>,
    opening_servers: HashMap<Id, (String, AbortHandle)>,
    reconnecting_servers: HashMap<String, AbortHandle>,
    /// Enter while waiting submits once, to the conversation selected at the time.
    pending_message: Option<PendingMessage>,
    discovering: Option<futures_util::future::BoxFuture<'static, (Vec<Model>, Vec<String>)>>,
    events: Option<broadcast::Receiver<Event>>,
    approvals: Option<broadcast::Receiver<ApprovalEvent>>,
    commands: Option<broadcast::Receiver<ExecEvent>>,
    /// A subagent started with `/name task`: its name, the task, and what it reports.
    exploring: Option<(String, String, mpsc::UnboundedReceiver<Explored>)>,
    /// What servers started from `/mcp` report back.
    mcp_events: (
        mpsc::UnboundedSender<McpEvent>,
        mpsc::UnboundedReceiver<McpEvent>,
    ),
    /// A sign-in to an MCP server under way, waiting as a block by the composer.
    mcp_sign: Option<McpSignIn>,
    /// The model and effort `/new` starts on: the last chosen, else the config's.
    start_with: (Option<String>, Option<Effort>),
    /// The session IDs of commands left running in the background.
    background: BTreeSet<u32>,
    /// The subagents this session started, oldest first, and what each running one does.
    children: Vec<Child>,
    progress: Option<mpsc::UnboundedReceiver<Progress>>,
    /// What each task call asked, by call id, until its subagent shows up.
    asked: HashMap<String, String>,
    /// The subagent shown in place of this session, with the session set aside meanwhile.
    focused: Option<Focused>,
    /// The agents strip's selected row, while ↓ has it.
    strip: Option<usize>,
    /// A rewind under way, which holds back messages and commands until it reports.
    rewinding: Option<rewind::Rewinding>,
    /// Where the last rewind started from, for the rewind picker's undo row: the session's last rewind record, until
    /// a message is sent after it.
    undo: Option<ops::Target>,
    /// The task panel's rows' screen lines, and the footer's tasks label, for clicks.
    task_rows: Vec<(Rect, usize)>,
    tasks_button: Option<Rect>,
    /// The session's context as its next request would send it, and the window: as its status gives them.
    context: Option<(u64, Option<u32>)>,
    model: String,
    effort: Option<Effort>,
    /// The working directory for people (`~/…`), for the footer.
    place: String,
    /// Whether the sidebar shows, and your themes, for `/theme`.
    sidebar: bool,
    sidebar_area: Rect,
    sidebar_top: usize,
    bar_area: Rect,
    pointer: Option<Position>,
    themes: theme::Themes,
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
    let mouse = start.ui.mouse;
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
        ui,
        mcp,
    } = start;
    let mut app = App::new(cwd.clone(), &options, &ui);
    app.start_mcp(&mcp);
    // models.dev's prices, for what calls cost: the copy rho has, then a fresh one.
    tokio::spawn(crate::pricing::load(crate::paths::cache_dir()));
    let mut loading = Some(tokio::spawn(crate::agent::prepare(
        cwd,
        store,
        options,
        mcp,
        Connections::load(),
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
            let discovering = app.discovering.is_some();
            let signing_in = app.login.is_some();
            let rewinding = app.rewinding.is_some();
            tokio::select! {
                _ = tokio::time::sleep_until(next_frame), if !draw => continue,
                result = async { app.login.as_mut().expect("checked").await }, if signing_in => {
                    app.login = None;
                    match result.map_err(anyhow::Error::from).and_then(|v| v) {
                        Ok(()) => app.activate(Kind::OpenAi, Access::ChatGpt),
                        Err(e) => {
                            app.view.notice(Level::Error, format!("ChatGPT sign-in: {e}"));
                            app.restore_pending();
                        }
                    }
                }
                input = keys.recv() => match input {
                    Some(input) => {
                        interactive = true;
                        app.input(input).await;
                    }
                    None => return Ok(()),
                },
                event = next(&mut app.events) => app.session_event(event).await,
                event = next(&mut app.approvals) => match event {
                    Ok(event) => app.approval(event),
                    Err(broadcast::error::RecvError::Lagged(_)) => app.resync_approvals(),
                    Err(broadcast::error::RecvError::Closed) => app.approvals = None,
                },
                event = next(&mut app.commands) => match event {
                    Ok(event) => app.command_event(event).await,
                    Err(broadcast::error::RecvError::Lagged(_)) => app.resync_commands().await,
                    Err(broadcast::error::RecvError::Closed) => app.commands = None,
                },
                Some(explored) = recv_explored(&mut app.exploring) => app.explored(explored).await,
                Some(progress) = recv(&mut app.progress) => app.progress(progress),
                Some(event) = app.mcp_events.1.recv() => app.mcp_event(event).await,
                Some(result) = app.opening_mcp.join_next_with_id(), if !preparing => app.initial_mcp_finished(result),
                // Label writes queue behind the turn. Keep drawing its events until it finishes.
                Some((session, title)) = app.titles.1.recv(), if app.abort.is_none() => app.apply_title(session, title).await,
                () = app.files.receive() => {}
                result = async { app.discovering.as_mut().expect("checked").await }, if discovering => {
                    app.discovered(result);
                }
                Some(line) = logs.0.recv() => app.log_line(line),
                loaded = async { loading.as_mut().expect("checked").await }, if preparing => {
                    loading = None;
                    app.ready(loaded??).await?;
                }
                report = async { app.rewinding.as_mut().expect("checked").finished().await }, if rewinding => {
                    app.rewound(report).await;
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
    (id, result, app.into_transcript())
}

/// Draws session `id`'s records into `view`, after what it holds: the edits recalled from `entries`, then
/// `history`, with each subagent's own calls under its task. Every way of showing a session again goes through it,
/// so they agree; edits that could not be read are said, and the conversation still shows.
async fn restore_view(
    view: &mut View,
    ready: &Prepared,
    id: &SessionId,
    entries: Result<Vec<manifatura::Entry>, impl std::fmt::Display>,
    history: &[manifatura::Message],
) {
    let mut calls = subagent_calls(ready, id).await;
    match entries {
        Ok(entries) => {
            view.recall_edits(&entries);
            // The line under each turn, from the branch shown.
            view.set_turn_facts(facts::turns(&facts::branch(&entries)));
            recount_spend(ready, id, &entries).await;
        }
        Err(error) => view.notice(
            Level::Warn,
            format!("could not read this session's edits: {error}"),
        ),
    }
    view.replay_with(history, &mut calls);
}

/// Counts again what session `id` and its subagents spent, from the costs saved in their records.
async fn recount_spend(ready: &Prepared, id: &SessionId, entries: &[manifatura::Entry]) {
    let mut sessions = vec![entries.to_vec()];
    if let Ok(metas) = ready.runtime.store().list().await {
        for meta in metas {
            if meta.lineage.as_ref().is_some_and(|l| &l.root == id)
                && let Ok(child) = ready.runtime.store().load(&meta.id).await
            {
                sessions.push(child);
            }
        }
    }
    crate::pricing::global().recount(id, &sessions);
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
        let call_id = match manifatura::lineage(&entries).map(|l| &l.origin) {
            Some(manifatura::Origin::Tool { call }) => Some(call.clone()),
            _ => None,
        };
        if let (Some(call_id), Ok(history)) = (call_id, child.history_so_far().await) {
            calls.insert(call_id, view::subagent_calls(history.as_ref()));
        }
    }
    calls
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
    fn new(cwd: PathBuf, options: &ChatOptions, ui: &UiOptions) -> Self {
        let place = crate::paths::tilde(&cwd);
        let mut view = View::new();
        view.verbosity = ui.verbosity;
        Self {
            modal: None,
            transcript: Transcript::default(),
            login: None,
            view,
            input: composer(),
            files: files::FilePicker::new(cwd),
            place,
            history: Vec::new(),
            browsing: None,
            log: VecDeque::new(),
            logs: ui.logs,
            logs_open: false,
            log_button: None,
            picked: 0,
            completions_hidden: false,
            sessions: Vec::new(),
            named: BTreeSet::new(),
            titles: mpsc::unbounded_channel(),
            asks: VecDeque::new(),
            armed: false,
            tick: 0,
            toast: None,
            quit: false,
            abort: None,
            ready: None,
            events: None,
            approvals: None,
            commands: None,
            exploring: None,
            mcp_events: mpsc::unbounded_channel(),
            opening_mcp: JoinSet::new(),
            opening_servers: HashMap::new(),
            reconnecting_servers: HashMap::new(),
            pending_message: None,
            discovering: None,
            mcp_sign: None,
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
            focused: None,
            strip: None,
            rewinding: None,
            undo: None,
            task_rows: Vec::new(),
            tasks_button: None,
            context: None,
            model: options.model.clone().unwrap_or_default(),
            effort: options.effort,
            sidebar: ui.sidebar,
            sidebar_area: Rect::default(),
            sidebar_top: 0,
            bar_area: Rect::default(),
            pointer: None,
            themes: ui.themes.clone(),
        }
    }

    async fn ready(&mut self, prepared: Prepared) -> Result<()> {
        if let Some(PendingMessage::AwaitingWorkspace(text)) = &mut self.pending_message {
            self.pending_message = Some(PendingMessage::ForSession {
                id: prepared.id.clone(),
                text: std::mem::take(text),
            });
        }
        self.model = prepared.model.clone();
        self.effort = prepared.effort;
        if !prepared.history.is_empty() {
            restore_view(
                &mut self.view,
                &prepared,
                &prepared.id,
                Ok::<_, String>(prepared.entries.clone()),
                &prepared.history,
            )
            .await;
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
        let entries = std::mem::take(&mut prepared.entries);
        self.ready = Some(prepared);
        self.discover_models();
        self.read_context();
        self.recall_rewind(&entries).await;
        self.subscribe_when_ready();
        Ok(())
    }

    fn log_line(&mut self, line: LogLine) {
        self.log.push_back(line);
        if self.log.len() > KEPT_LOG_LINES {
            self.log.pop_front();
        }
    }

    /// A session that could not be opened or written to, in words: one another rho holds says what to do instead.
    pub(super) fn session_error(error: &manifatura::Error) -> String {
        match error {
            manifatura::Error::Store(e) if e.is_conflict() => {
                "this session is open in another rho: /new starts a fresh one, /sessions picks another".into()
            }
            error => error.to_string(),
        }
    }

    /// This session's view, whether it is shown or a subagent's is.
    pub(super) fn main_view(&mut self) -> &mut View {
        match &mut self.focused {
            Some(focused) => &mut focused.session,
            None => &mut self.view,
        }
    }

    pub(super) fn main_view_ref(&self) -> &View {
        self.focused.as_ref().map_or(&self.view, |f| &f.session)
    }

    /// The subagent shown in place of the session, if one is.
    pub(super) fn viewing(&self) -> Option<usize> {
        self.focused.as_ref().map(|f| f.child)
    }

    /// The conversations on the screen: the one shown, and the session's set aside beside it.
    pub(super) fn panes_mut(&mut self) -> impl Iterator<Item = &mut Transcript> {
        std::iter::once(&mut self.transcript)
            .chain(self.focused.as_mut().map(|f| &mut f.transcript))
    }

    /// What the session's receiver gave: an event, word that some were missed, or its end.
    /// The session's context, as its status gives it: measured by the last reply, estimated after.
    pub(super) fn read_context(&mut self) {
        let Some(ready) = &self.ready else { return };
        let status = ready.session().status();
        self.context =
            Some((status.context_tokens, status.context_window)).filter(|(tokens, _)| *tokens > 0);
    }

    async fn session_event(&mut self, received: Result<Event, broadcast::error::RecvError>) {
        match received {
            Ok(event) => self.event(event).await,
            Err(broadcast::error::RecvError::Lagged(_)) => self.resync_events().await,
            Err(broadcast::error::RecvError::Closed) => self.events = None,
        }
    }

    /// A session event: to the transcript, and the context meter.
    async fn event(&mut self, event: Event) {
        self.main_view().apply(&event);
        self.read_context();
        match &event {
            // What a task call asks names its subagent in the task list.
            Event::ActionStarted {
                call_id,
                name,
                input,
                ..
            } if name == manifatura::kit::task::TASK_TOOL => {
                let asked = ["description", "prompt"]
                    .iter()
                    .find_map(|key| input[key].as_str())
                    .unwrap_or_default();
                self.asked.insert(call_id.clone(), asked.to_owned());
            }
            // A command whose exit the model read is done with.
            Event::ActionResult { name, .. } if name == STDIN_TOOL => self.forget_finished(),
            Event::TurnCompleted { result, .. } => {
                self.abort = None;
                if matches!(result, Err(e) if !matches!(e, manifatura::Error::Aborted)) {
                    self.overflowed().await;
                }
                // A first turn is what puts a new session in the store.
                // Don't move rows under an open picker or its confirmation.
                let sessions_open = matches!(self.modal, Some(Modal::Sessions(_)))
                    || matches!(&self.modal, Some(Modal::Confirm(confirm)) if confirm.touches_sessions());
                if !sessions_open && let Some(ready) = &self.ready {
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
    fn toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            expires: std::time::Instant::now() + Duration::from_secs(2),
        });
    }

    fn ticking(&self) -> bool {
        !self.startup_complete()
            || self.toast.is_some()
            || self.discovering.is_some()
            || self.login.is_some()
            || self.rewinding.is_some()
            || self.view.is_busy()
            || self.main_view_ref().is_busy()
            || matches!(self.modal, Some(Modal::Tasks(_)))
    }

    fn startup_readiness(&self) -> StartupReadiness {
        let Some(ready) = &self.ready else {
            return StartupReadiness::LoadingWorkspace;
        };
        if ready
            .servers
            .iter()
            .any(|server| matches!(server.status, crate::mcp::Status::Starting))
        {
            StartupReadiness::WaitingForMcp
        } else {
            StartupReadiness::Ready
        }
    }

    fn startup_complete(&self) -> bool {
        self.startup_readiness() == StartupReadiness::Ready
    }

    fn subscribe_when_ready(&mut self) {
        if self.startup_complete() && self.events.is_none() {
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
            Event::TurnCompleted { result, .. } => {
                let child = &mut self.children[at];
                child.finished = Some((std::time::Instant::now(), tasks::Ended::of(result)));
                child.doing.clear();
            }
            // What it is doing now, for the agents strip.
            Event::ActionStarted { name, input, .. } => {
                self.children[at].doing = view::call_line(name, input);
            }
            _ => {}
        }
        if self.viewing() == Some(at) {
            self.view.apply(&progress.event);
        }
    }

    /// Forgets the subagents of a session no longer shown.
    fn forget_children(&mut self) {
        // Back to this session's view first, if a subagent's was shown.
        self.unstash_session();
        self.children.clear();
        self.asked.clear();
        self.strip = None;
        if matches!(self.modal, Some(Modal::Tasks(_))) {
            self.modal = None;
        }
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
            .filter(|p| self.viewing().is_none() && self.text().is_empty() && p.text != typed(WAKE))
        {
            self.rewind_to(point, Restore::Conversation);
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
            self.panes_mut().for_each(Transcript::cancel_drag);
        }
        if self.sidebar_input(&input) {
            return;
        }
        if matches!(self.modal, Some(Modal::Connect(_))) {
            let action = {
                let none = Connections::default();
                let now = self
                    .ready
                    .as_ref()
                    .map_or(&none, |ready| &ready.connections);
                match &mut self.modal {
                    Some(Modal::Connect(dialog)) => dialog.input(input, now),
                    _ => None,
                }
            };
            if let Some(action) = action {
                let mut back = self.modal.take();
                match action {
                    ConnectAction::Disconnect(kind) => {
                        self.modal = Some(Modal::Confirm(Confirm::disconnect(
                            kind,
                            back.take().map(Box::new),
                        )));
                    }
                    ConnectAction::Connect(Kind::OpenAi, Access::ChatGpt) => {
                        self.modal = None;
                        self.connect_chatgpt().await;
                    }
                    ConnectAction::Connect(kind, access) => {
                        self.modal = None;
                        self.activate(kind, access);
                    }
                    ConnectAction::Server { url, key } => {
                        self.modal = None;
                        self.connect_server(&url, key).await;
                    }
                    ConnectAction::Cancel => self.modal = None,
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
                self.panes_mut()
                    .for_each(|pane| pane.wheel(column, row, up));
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
                    match self.modal {
                        Some(Modal::Tasks(_)) => self.modal = None,
                        _ => self.open_tasks(),
                    }
                } else if let Some(&(_, i)) =
                    self.task_rows.iter().find(|(rect, _)| rect.contains(at))
                {
                    let action = self.tasks_click(i);
                    self.act(action).await;
                } else {
                    self.panes_mut().for_each(|pane| pane.press(column, row));
                }
            }
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column,
                row,
                ..
            }) => {
                self.panes_mut().for_each(|pane| pane.motion(column, row));
            }
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column,
                row,
                ..
            }) => {
                let released: Vec<_> = self
                    .panes_mut()
                    .filter_map(|pane| pane.release(column, row))
                    .collect();
                if let Some((text, what)) = released.into_iter().next() {
                    self.copy_text(&text, &what).await;
                }
            }
            // A pasted address goes into the sign-in that waits for it.
            Input::Paste(text) if self.mcp_sign.is_some() && self.asks.is_empty() => {
                if let Some(sign) = &mut self.mcp_sign {
                    sign.address.push_str(text.trim());
                }
            }
            Input::Paste(text) if self.asks.is_empty() && self.modal.is_some() => {
                if let Some(Modal::Rename(input)) = &mut self.modal {
                    input.insert_str(text.replace("\r\n", " ").replace(char::is_control, " "));
                }
            }
            Input::Paste(text)
                if self.asks.is_empty() && self.modal.is_none() && self.strip.is_none() =>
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

    /// The session picker, while it is open.
    fn session_pick(&self) -> Option<&sessions::SessionPicker> {
        match &self.modal {
            Some(Modal::Sessions(pick)) => Some(pick),
            _ => None,
        }
    }

    fn session_pick_mut(&mut self) -> Option<&mut sessions::SessionPicker> {
        match &mut self.modal {
            Some(Modal::Sessions(pick)) => Some(pick),
            _ => None,
        }
    }

    /// The task panel, while it is open.
    fn tasks_open(&self) -> Option<&Tasks> {
        match &self.modal {
            Some(Modal::Tasks(tasks)) => Some(tasks),
            _ => None,
        }
    }

    /// A key for the picker or dialog open: each says when it closes, and what to do then.
    async fn modal_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(self.modal, Some(Modal::Confirm(_))) {
            return self.confirm_key(key).await;
        }
        if matches!(self.modal, Some(Modal::Rewind(_))) {
            let Some(Modal::Rewind(mut rewind)) = self.modal.take() else {
                return;
            };
            match rewind.key(key) {
                Some(Outcome::Cancel) => {}
                Some(Outcome::Go(point, restore))
                    if matches!(restore, Restore::Both | Restore::Code) =>
                {
                    self.modal = Some(Modal::Confirm(Confirm::rewind(
                        point,
                        restore,
                        Some(Box::new(Modal::Rewind(rewind))),
                    )));
                }
                Some(Outcome::Go(point, restore)) => self.rewind_to(point, restore),
                Some(Outcome::Undo) => self.undo_rewind(),
                None => self.modal = Some(Modal::Rewind(rewind)),
            }
            return;
        }
        if matches!(self.modal, Some(Modal::Sessions(_))) {
            let Some(Modal::Sessions(mut pick)) = self.modal.take() else {
                return;
            };
            let selected = pick.search.selected;
            let found = self.resume_found_for(&pick.search.query);
            let at = found.get(selected).map(|(i, _)| *i);
            match (key.code, ctrl) {
                (KeyCode::Char('d'), true) => {
                    let Some(session) = at.and_then(|at| self.sessions.get(at)) else {
                        self.modal = Some(Modal::Sessions(pick));
                        return;
                    };
                    let id = session.id.clone();
                    let name = session
                        .label
                        .clone()
                        .unwrap_or_else(|| id.as_str().to_owned());
                    let current = self.ready.as_ref().is_some_and(|ready| ready.id == id);
                    if let Some(reason) = self.delete_blocker(&id) {
                        self.toast(reason);
                        self.modal = Some(Modal::Sessions(pick));
                        return;
                    }
                    self.modal = Some(Modal::Confirm(Confirm::delete_session(
                        id,
                        name,
                        current,
                        Some(Box::new(Modal::Sessions(pick))),
                    )));
                }
                (KeyCode::Enter, _) => {
                    self.modal = None;
                    if let Some(id) = at
                        .and_then(|at| self.sessions.get(at))
                        .map(|session| session.id.clone())
                    {
                        self.resume(id).await;
                    }
                }
                _ => {
                    if pick.search.key(&key, found.len()) == palette::Nav::Close {
                        self.modal = None;
                    } else {
                        self.modal = Some(Modal::Sessions(pick));
                    }
                }
            }
            return;
        }
        match &mut self.modal {
            None
            | Some(Modal::Connect(_))
            | Some(Modal::Confirm(_))
            | Some(Modal::Rewind(_))
            | Some(Modal::Sessions(_)) => {}
            Some(Modal::Rename(input)) => match key.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Enter => self.save_rename().await,
                KeyCode::Tab | KeyCode::BackTab => {}
                KeyCode::Char('j' | 'm') if ctrl => {}
                _ => {
                    if !compose::edit(input, key) {
                        input.input(key);
                    }
                }
            },
            Some(Modal::Models(pick)) => match pick.key(key) {
                Some(models::Outcome::Cancel) => self.modal = None,
                Some(models::Outcome::Choose(model, effort)) => {
                    self.modal = None;
                    self.use_model(model, effort).await;
                }
                None => {}
            },
            Some(Modal::Mcp(pick)) => {
                if let Some(ready) = &self.ready
                    && let Some(outcome) = pick.key(key, &ready.servers)
                {
                    self.mcp_outcome(outcome).await;
                }
            }
            Some(Modal::Skills(pick)) => match pick.key(key) {
                Some(skills::Outcome::Close) => self.modal = None,
                Some(skills::Outcome::Insert(name)) => {
                    self.modal = None;
                    self.input = composer();
                    self.input.insert_str(format!("/skill:{name} "));
                }
                Some(skills::Outcome::Availability(name, off)) => {
                    self.change_skill_availability(name, off);
                }
                Some(skills::Outcome::Discovery(name, visibility)) => {
                    self.change_skill_discovery(name, visibility);
                }
                None => {}
            },
            Some(Modal::Listing(list)) => match list.key(key) {
                Some(listing::Outcome::Close) => self.modal = None,
                Some(listing::Outcome::Run(act)) => {
                    self.modal = None;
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
            },
            Some(Modal::Tasks(_)) => {
                let action = self.tasks_key(key);
                self.act(action).await;
            }
        }
    }

    /// A key in a confirmation modal: confirm, cancel back to what opened it, or ignore.
    async fn confirm_key(&mut self, key: KeyEvent) {
        let Some(Modal::Confirm(mut confirm)) = self.modal.take() else {
            return;
        };
        match confirm.key(key) {
            confirm::Key::Ignore => self.modal = Some(Modal::Confirm(confirm)),
            confirm::Key::Cancel => self.modal = confirm.back.take().map(|back| *back),
            confirm::Key::Confirm => match confirm.action.clone() {
                confirm::Action::DeleteSession(id) => {
                    if let Some(reason) = self.delete_blocker(&id) {
                        confirm.set_problem(reason);
                        self.modal = Some(Modal::Confirm(confirm));
                    } else {
                        self.modal = confirm.back.take().map(|back| *back);
                        self.delete_session(&id).await;
                    }
                }
                confirm::Action::Disconnect(kind) => self.disconnect_provider(kind),
                confirm::Action::Quit => self.quit = true,
                confirm::Action::Rewind { point, restore } => self.rewind_to(point, restore),
            },
        }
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
        if self.modal.is_some() {
            return self.modal_key(key).await;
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
        if self.viewing().is_some() {
            match (key.code, ctrl) {
                (KeyCode::Esc, _) => return self.focus(None).await,
                (KeyCode::Char('c'), true) if self.text().is_empty() => {
                    return self.focus(None).await;
                }
                _ => {}
            }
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
        // Shift-Tab: auto mode on or off; not while a completion list is open, where it would surprise.
        if key.code == KeyCode::BackTab {
            if !self.commanding() && self.completions().is_empty() {
                self.toggle_auto();
            }
            return;
        }
        if !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Tab) {
            self.picked = 0;
        }
        // By word and by line: Alt and Cmd with the arrows, Backspace and Delete.
        if compose::edit(&mut self.input, key) {
            return;
        }
        match (key.code, ctrl) {
            (KeyCode::Char('c'), true) => {
                if self.view.is_busy() {
                    self.interrupt();
                } else if !self.text().is_empty() {
                    self.input = composer();
                    self.browsing = None;
                } else if self.armed {
                    self.request_quit();
                } else {
                    self.armed = true;
                }
            }
            (KeyCode::Char('d'), true) if self.text().is_empty() && !self.view.is_busy() => {
                self.request_quit()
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
                self.strip = Some(self.shown_in(&self.agents()));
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
        match clipboard::copy_to_clipboard(text).await {
            Ok(_) => self.toast("Copied to clipboard"),
            Err(error) => self
                .view
                .notice(Level::Warn, format!("could not copy {kind}: {error}")),
        }
    }

    fn change_skill_availability(&mut self, name: String, off: bool) {
        let Some(ready) = &mut self.ready else { return };
        if let Err(error) = ready.skill_overrides.set_disabled(&name, off) {
            self.view.notice(Level::Error, format!("{error:#}"));
            return;
        }
        if off {
            ready.disabled_skills.insert(name);
        } else {
            ready.disabled_skills.remove(&name);
        }
        self.refresh_skills();
        self.toast(if off {
            "Skill disabled"
        } else {
            "Skill enabled"
        });
    }

    fn change_skill_discovery(&mut self, name: String, visibility: manifatura::skills::Visibility) {
        let Some(ready) = &mut self.ready else { return };
        let path = ready.cwd.join(crate::paths::PROJECT_CONFIG);
        let mut all = match crate::paths::project_config(&ready.cwd) {
            Ok(project) => project.skills,
            Err(error) => {
                self.view.notice(Level::Error, format!("{error:#}"));
                return;
            }
        };
        if all.get(&name) == Some(&manifatura::skills::Visibility::Off) {
            ready.project_skills = all;
            self.refresh_skills();
            self.toast(format!("{name} disabled by project"));
            return;
        }
        all.insert(name, visibility);
        if let Err(error) = crate::paths::save_skills(&path, &all) {
            self.view.notice(Level::Error, format!("{error:#}"));
            return;
        }
        ready.project_skills = all;
        self.refresh_skills();
    }

    fn refresh_skills(&mut self) {
        let Some(ready) = &mut self.ready else { return };
        ready.refresh_skills();
        if let Some(Modal::Skills(picker)) = &mut self.modal {
            picker.refresh(&ready.project_skills, &ready.disabled_skills);
        }
    }

    /// Does what the task panel asked.
    async fn act(&mut self, action: Action) {
        match action {
            Action::Nothing => {}
            Action::Close => self.modal = None,
            Action::Kill(id) => {
                let stopped = self
                    .ready
                    .as_ref()
                    .is_some_and(|ready| ready.exec.kill(&ready.id, id));
                if stopped {
                    self.background.remove(&id);
                    self.toast(format!("Stopped command {id}"));
                }
            }
            Action::Focus(i) => {
                self.modal = None;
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
        let commanding = self.commanding();
        if key.code == KeyCode::Esc && (files || commanding) {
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
            return (files || commanding)
                && matches!(code, KeyCode::Up | KeyCode::Down | KeyCode::Tab)
                || files
                    && code == KeyCode::Enter
                    && key.modifiers.is_empty()
                    && self.files.searching();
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
        if !is_command(first) {
            if self.pending_message.is_some() {
                self.toast("Already queued a message · draft not sent");
                return;
            }
            self.discover_models();
            match self.prompt_readiness() {
                PromptReadiness::Waiting(_) => {
                    self.pending_message = Some(match &self.ready {
                        Some(ready) => PendingMessage::ForSession {
                            id: ready.id.clone(),
                            text,
                        },
                        None => PendingMessage::AwaitingWorkspace(text),
                    });
                    self.input = composer();
                    self.browsing = None;
                    return;
                }
                PromptReadiness::RequiresAction(action) if !text.starts_with('/') => {
                    return self.request_action(action);
                }
                PromptReadiness::Ready => self.prepare_prompt(),
                PromptReadiness::RequiresAction(_) => {}
            }
        }
        self.input = composer();
        self.browsing = None;
        self.submit(text).await;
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
        if self.pending_message.is_none()
            || matches!(self.prompt_readiness(), PromptReadiness::Waiting(_))
        {
            return;
        }
        let Some(PendingMessage::ForSession { id, text }) = self.pending_message.take() else {
            return;
        };
        let ready = self.ready.as_ref().expect("workspace loaded");
        if id != ready.id {
            // The destination may be a fresh conversation with no history in the store yet.
            if !self.show_session(id).await {
                self.history.push(text);
                self.toast("Not sent · ↑ to recall");
                return;
            }
        }
        // A newly focused child is not the session that accepted this message.
        if self.viewing().is_some() {
            self.history.push(text);
            self.toast("Not sent · ↑ to recall");
        } else if self.can_send() {
            self.submit(text).await;
        } else {
            self.restore_unsent(text);
        }
    }

    fn restore_pending(&mut self) {
        if let Some(
            PendingMessage::ForSession { text, .. } | PendingMessage::AwaitingWorkspace(text),
        ) = self.pending_message.take()
        {
            self.restore_unsent(text);
        }
    }

    fn restore_unsent(&mut self, text: String) {
        if self.text().is_empty() {
            self.input.insert_str(text);
        } else {
            self.history.push(text);
            self.toast("Not sent · ↑ to recall");
        }
    }

    /// Connects `kind` through `access`, keeping it for next time; its models are in `/models` from now on.
    fn activate(&mut self, kind: Kind, access: Access) {
        match crate::provider::connect(kind, access) {
            Ok(()) => self.reconnect_provider(kind),
            Err(e) => {
                self.view.notice(Level::Error, format!("{e:#}"));
                self.restore_pending();
            }
        }
    }

    /// Disconnects `kind`; the other providers stay connected.
    fn disconnect_provider(&mut self, kind: Kind) {
        match crate::provider::disconnect(kind) {
            Ok(()) => self.reconnect_provider(kind),
            Err(e) => self.view.notice(Level::Error, format!("{e:#}")),
        }
    }

    /// Quits rho, asking first when work is still running.
    pub(super) fn request_quit(&mut self) {
        self.armed = false;
        let mut details = Vec::new();
        if self.view.is_busy()
            || self.main_view_ref().is_busy()
            || self.abort.is_some()
            || self.exploring.is_some()
        {
            details.push("The agent is still working.".to_owned());
        }
        let children = self
            .children
            .iter()
            .filter(|child| child.finished.is_none())
            .count();
        if children > 0 {
            details.push(format!(
                "{} still running.",
                self::view::counted(children, "subagent", "subagents")
            ));
        }
        if !self.background.is_empty() {
            details.push(format!(
                "{} will stop.",
                self::view::counted(
                    self.background.len(),
                    "background command",
                    "background commands"
                )
            ));
        }
        if self.rewinding.is_some() {
            details.push("A rewind is still running.".to_owned());
        }
        if self.login.is_some() {
            details.push("ChatGPT sign-in is still running.".to_owned());
        }
        if self.pending_message.is_some() {
            details.push("A queued message will not be sent.".to_owned());
        }
        if details.is_empty() {
            self.quit = true;
        } else {
            self.modal = Some(Modal::Confirm(Confirm::quit(details)));
        }
    }

    /// Reads the connections again and routes what they offer, after `changed` connected or disconnected. Their
    /// models are listed again when next needed.
    fn reconnect_provider(&mut self, changed: Kind) {
        let Some(ready) = &mut self.ready else { return };
        let connections = match Connections::load() {
            Ok(connections) => connections,
            Err(e) => {
                self.view.notice(Level::Error, format!("{e:#}"));
                return self.restore_pending();
            }
        };
        connections.register(&ready.registry);
        ready.models.clear();
        let text = match connections.get(changed) {
            Some(_) => format!("Connected to {} · /models", changed.title()),
            None => format!("Disconnected from {}", changed.title()),
        };
        ready.connections = connections;
        self.toast(text);
        self.discovering = None;
        self.discover_models();
    }

    /// Connects to the OpenAI-compatible server at `url` once it answers with its models, and keeps it for next
    /// time. A server with one model, as `llama-server` is, has it chosen too.
    async fn connect_server(&mut self, url: &str, key: Option<String>) {
        let server = match Server::new(url, key) {
            Ok(server) => server,
            Err(error) => return self.view.notice(Level::Error, error.to_string()),
        };
        if let Err(error) = Connections::probe(&server).await {
            return self.view.notice(Level::Error, format!("{error:#}"));
        }
        if let Err(error) = crate::provider::connect(Kind::Server, Access::Server(server.clone())) {
            return self.view.notice(Level::Error, format!("{error:#}"));
        }
        self.use_server(server).await;
    }

    /// Talks to `server` from now on, beside the other providers, and lists every provider's models again.
    async fn use_server(&mut self, server: Server) {
        self.discovering = None;
        let Some(ready) = &mut self.ready else { return };
        ready.connections.set_server(server);
        ready.connections.register(&ready.registry);
        let (models, problems) = ready.connections.models(&ready.registry).await;
        for problem in problems {
            self.view
                .notice(Level::Warn, format!("Could not list models: {problem}"));
        }
        let Some(ready) = &mut self.ready else { return };
        let served: Vec<&Model> = models
            .iter()
            .filter(|m| m.slug.starts_with(&format!("{}/", Kind::Server.name())))
            .collect();
        // Nothing is chosen for you, even a server's only model: until you choose, no model is shown.
        let note = match served.len() {
            1 => "1 model · /models to choose it".to_owned(),
            n => format!("{n} models · /models to choose one"),
        };
        ready.models = models;
        self.toast(format!("Connected · {note}"));
    }

    /// OpenAI through the ChatGPT plan: signs in first unless rho is signed in to a plan that allows it.
    async fn connect_chatgpt(&mut self) {
        let sign_in = crate::provider::chatgpt();
        if sign_in.account().is_some_and(|a| a.plan_usage) {
            return self.activate(Kind::OpenAi, Access::ChatGpt);
        }
        match sign_in.login().await {
            Ok(login) => {
                crate::cli::open_browser(login.url());
                self.toast("Remote sign-in: rho auth login");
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
    }

    // Poll alongside input, not inside the Enter handler. Dropping the future on reconnect
    // also prevents an old provider's response from updating the registry.
    fn discover_models(&mut self) {
        let Some(ready) = &self.ready else { return };
        if self.discovering.is_some() || !ready.models.is_empty() || ready.connections.is_empty() {
            return;
        }
        if self.model.starts_with("openai/")
            && matches!(
                ready.connections.get(Kind::OpenAi),
                Some(crate::provider::Connection::Key { .. })
            )
        {
            return;
        }
        let connections = ready.connections.clone();
        let registry = ready.registry.clone();
        self.discovering = Some(Box::pin(async move { connections.models(&registry).await }));
    }

    fn discovered(&mut self, (models, problems): (Vec<Model>, Vec<String>)) {
        self.discovering = None;
        let Some(ready) = &mut self.ready else { return };
        let openai_key = matches!(
            ready.connections.get(Kind::OpenAi),
            Some(crate::provider::Connection::Key { .. })
        );
        for problem in problems {
            let hint = if problem.starts_with("OpenAI:") && openai_key {
                "; select a known model with /models openai/<model-id>"
            } else {
                ""
            };
            self.view.notice(
                Level::Warn,
                format!("Could not list models: {problem}{hint}"),
            );
        }
        ready.models = models;
        if ready.models.is_empty() {
            self.view
                .notice(Level::Warn, "No connected provider lists models · /connect");
        }
    }

    /// Lists the connected providers' models unless they are listed. An OpenAI model named outright works even
    /// when the key may not list models.
    async fn load_models(&mut self, requested: &str) -> bool {
        let Some(ready) = &mut self.ready else {
            return false;
        };
        if ready.connections.is_empty() {
            self.modal = Some(Modal::Connect(Dialog::new()));
            return false;
        }
        let openai_key = matches!(
            ready.connections.get(Kind::OpenAi),
            Some(crate::provider::Connection::Key { .. })
        );
        if openai_key
            && let Some(id) = requested.strip_prefix("openai/")
            && !ready.models.iter().any(|m| m.slug == requested)
        {
            if !ready.connections.offers(&ready.models, requested) {
                self.view.notice(
                    Level::Warn,
                    format!("Invalid OpenAI model: {requested}; use /models to choose one"),
                );
                return false;
            }
            ready.models.push(Model::api(id));
            self.discovering = None;
            return true;
        }
        if ready.models.is_empty() {
            let result = match self.discovering.take() {
                Some(request) => request.await,
                None => ready.connections.models(&ready.registry).await,
            };
            let found = !result.0.is_empty();
            self.discovered(result);
            return found;
        }
        true
    }

    fn prompt_readiness(&self) -> PromptReadiness {
        use PromptReadiness::*;
        use RequiredAction::*;
        let Some(ready) = &self.ready else {
            return Waiting(WaitReason::Workspace);
        };
        // Steering an existing turn does not need a provider or a new model.
        if let Some(child) = self.viewing().and_then(|i| self.children.get(i)) {
            return if child.finished.is_some() {
                RequiresAction(ReturnToSession)
            } else {
                Ready
            };
        }
        if self.rewinding.is_some() {
            return RequiresAction(RetryAfterRewind);
        }
        if self.exploring.is_some() {
            return RequiresAction(RetryAfterExploration);
        }
        if self.view.is_busy() {
            return Ready;
        }
        if !self.startup_complete() {
            return Waiting(WaitReason::Mcp);
        }
        if self.login.is_some() {
            return Waiting(WaitReason::SignIn);
        }
        if self.discovering.is_some() {
            return Waiting(WaitReason::Models);
        }
        if ready.connections.is_empty() {
            return RequiresAction(Connect);
        }
        if !ready.connections.offers(&ready.models, &self.model) {
            return RequiresAction(if ready.models.is_empty() {
                RetryDiscovery
            } else {
                SelectModel
            });
        }
        Ready
    }

    fn request_action(&mut self, action: RequiredAction) {
        use RequiredAction::*;
        match action {
            Connect => {
                self.modal = Some(Modal::Connect(Dialog::new()));
            }
            SelectModel => {
                let ready = self.ready.as_ref().expect("loaded models");
                if !self.model.is_empty() {
                    self.view.notice(
                        Level::Warn,
                        format!(
                            "{} is not offered by a connected provider ({}) · choose a model",
                            self.model,
                            ready.connections.label()
                        ),
                    );
                }
                self.modal = Some(Modal::Models(ModelPicker::new(
                    &ready.models,
                    &self.model,
                    self.effort,
                )));
            }
            RetryDiscovery => self
                .view
                .notice(Level::Warn, "No models available · /models to retry"),
            ReturnToSession => self.toast("Subagent finished · Esc to return"),
            RetryAfterRewind => self.toast("Send again after rewind"),
            RetryAfterExploration => self.toast("Send after exploration · Esc to stop"),
        }
    }

    fn prepare_prompt(&mut self) {
        if self.viewing().is_some() || self.view.is_busy() {
            return;
        }
        let ready = self.ready.as_mut().expect("ready to send");
        if let Some(id) = self.model.strip_prefix("openai/")
            && !ready.models.iter().any(|m| m.slug == self.model)
        {
            ready.models.push(Model::api(id));
        }
        self.effort = fit_effort(&ready.models, &self.model, self.effort);
    }

    fn can_send(&mut self) -> bool {
        match self.prompt_readiness() {
            PromptReadiness::Ready => {
                self.prepare_prompt();
                true
            }
            PromptReadiness::RequiresAction(action) => {
                self.request_action(action);
                false
            }
            PromptReadiness::Waiting(reason) => {
                self.toast(format!("{}; message not sent", reason.description()));
                false
            }
        }
    }

    /// Sends `text` to the agent, shown as `shown`: as a new turn, or while it works, before its next step.
    async fn send(&mut self, shown: String, text: String) {
        let Some(ready) = &self.ready else {
            self.toast("Still connecting");
            return;
        };
        // A subagent shown: what is typed steers it while it runs.
        if let Some(child) = self.viewing().and_then(|i| self.children.get(i)) {
            let session = ready.runtime.session(&ready.agent, child.id.clone());
            let agent = child.agent.clone();
            match child.finished.is_none() && session.steer(text).is_some() {
                true => self
                    .view
                    .push(Item::User(format!("{shown}  (sent to {agent})"))),
                false => self.toast(format!("{agent} finished · Esc to return")),
            }
            return;
        }
        if self.view.is_busy() {
            // Sent while the agent works: it reads it before its next step.
            match ready.session().steer(text).is_some() {
                true => {
                    // A message sent after a rewind is where its undo ends.
                    self.undo = None;
                    self.view
                        .push(Item::User(format!("{shown}  (sent while working)")));
                }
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

    /// Starts a turn for `text`, which the transcript already shows.
    async fn prompt(&mut self, text: String) {
        self.pin().await;
        let Some(ready) = &self.ready else { return };
        match ready.session().prompt(text).await {
            Ok(turn) => {
                // A message sent after a rewind is where its undo ends.
                self.undo = None;
                self.abort = Some(turn.abort_handle());
                // The screen follows the session's events; the turn's own result adds nothing to them.
                tokio::spawn(async move {
                    let _ = turn.wait().await;
                });
            }
            Err(error) => self.view.notice(Level::Error, Self::session_error(&error)),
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
            name: manifatura::kit::task::TASK_TOOL.into(),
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
            name: manifatura::kit::task::TASK_TOOL.into(),
            outcome: Ok(report.clone()),
            sent: report.clone(),
            duration_ms: 0,
        });
        self.main_view().apply(&Event::TurnCompleted {
            turn: DELEGATED.into(),
            result: if aborted {
                Err(manifatura::Error::Aborted)
            } else {
                Ok(())
            },
            usage: Default::default(),
        });
        if !aborted {
            self.prompt(agent_message(&agent, &task, &report.output))
                .await;
        }
    }

    /// Switches this session to `model` at `effort`, and makes them where new sessions start, here and in the
    /// config.
    async fn use_model(&mut self, model: String, effort: Option<Effort>) {
        let Some(ready) = &self.ready else { return };
        // A session no message was sent in records the choice with its first one (`pin`): only sending stores a
        // session, so choosing alone stores nothing.
        let started = ready.session().entries().await.map_or(true, |entries| {
            entries
                .iter()
                .any(|e| matches!(e.record, manifatura::Record::Message { .. }))
        });
        if started
            && model != self.model
            && let Err(error) = ready.session().set_model(model.clone()).await
        {
            self.view
                .notice(Level::Error, format!("could not switch: {error}"));
            return;
        }
        self.model = model;
        // `None` is the model's default, a choice like any other.
        if effort != self.effort {
            match started {
                true => match ready.session().set_reasoning(effort).await {
                    Ok(()) => self.effort = effort,
                    Err(error) => self
                        .view
                        .notice(Level::Error, format!("could not set the effort: {error}")),
                },
                false => self.effort = effort,
            }
        }
        self.start_with = (Some(self.model.clone()), self.effort);
        let label = self.effort.map(|e| effort_label(Some(e)));
        let saved = crate::paths::save_choice(&ready.config_path, &self.model, label.as_deref());
        self.toast = None;
        if let Err(error) = saved {
            self.view.notice(
                Level::Warn,
                format!("could not save it to your config: {error:#}"),
            );
        }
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
        if self.startup_complete() && self.viewing().is_none() && !self.view.is_busy() {
            self.redraw().await;
        }
        if let Some(Err(error)) = saved {
            self.view.notice(
                Level::Warn,
                format!("could not save it to your config: {error:#}"),
            );
        }
    }

    /// After the screen fell behind the session's events and missed some: the conversation read again from the
    /// session, and a turn still running followed from where it is.
    pub(super) async fn resync_events(&mut self) {
        let Some(ready) = &self.ready else { return };
        let session = ready.session();
        let history = match session.history_so_far().await {
            Ok(history) => history,
            Err(error) => {
                self.main_view().notice(
                    Level::Warn,
                    format!(
                        "missed some of the session's events, and could not read it again: {error}"
                    ),
                );
                return;
            }
        };
        let entries = session.entries().await;
        let running = session.is_running();
        let shown = match &mut self.focused {
            Some(focused) => &mut focused.session,
            None => &mut self.view,
        };
        let mut view = View::new();
        view.verbosity = shown.verbosity;
        view.clear();
        restore_view(&mut view, ready, &ready.id, entries, &history).await;
        if running {
            view.follow(&history);
        } else {
            // Its end was among the events missed; those still on their way show nothing read again.
            view.already_shown();
            self.abort = None;
        }
        *shown = view;
        self.toast("Conversation refreshed");
    }

    /// Draws this session's conversation again, the scrollback wiped first; `false` when it could not be read.
    async fn redraw(&mut self) -> bool {
        let Some(ready) = &self.ready else {
            return false;
        };
        let history = match ready.session().history_so_far().await {
            Ok(history) => history,
            Err(error) => {
                self.view.notice(
                    Level::Warn,
                    format!("could not read the conversation: {error}"),
                );
                return false;
            }
        };
        let entries = ready.session().entries().await;
        self.view.clear();
        restore_view(&mut self.view, ready, &ready.id, entries, &history).await;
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
                if let Some(Err(error)) = saved {
                    self.view.notice(
                        Level::Warn,
                        format!("could not save it to your config: {error:#}"),
                    );
                }
            }
        }
    }

    /// What `/effort` completes to: `default`, which sends none (naming the level it is where the catalog says),
    /// then the model's levels.
    fn effort_choices(&self) -> Vec<(String, String)> {
        let default = match self.default_effort() {
            Some(effort) => format!(
                "sends none; the model's own: {}",
                effort_label(Some(effort))
            ),
            None => "sends none; the model reasons at its own".into(),
        };
        std::iter::once(("default".to_owned(), default))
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
        // The model's default (`None`) is pinned too, so a later default in the config does not move it.
        if status.session_reasoning != Some(self.effort)
            && let Err(error) = ready.session().set_reasoning(self.effort).await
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
        for command in COMMANDS {
            let act = match command.argument.is_empty() {
                true => listing::Act::Command(command.name.to_owned()),
                false => listing::Act::Insert(format!("{} ", command.name)),
            };
            entries.push(listing::Entry::new("commands", command.usage(), command.about).run(act));
        }
        for (key, what) in listing::KEYS {
            entries.push(listing::Entry::new("keys", key, what));
        }
        self.modal = Some(Modal::Listing(listing::Listing::everything(
            entries, narrowed,
        )));
    }

    /// The session's state, a row each: what, and its value.
    fn status(&self) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        if !self.model.is_empty() {
            rows.push((
                "model".to_owned(),
                format!("{} · {} effort", self.model, self.effort_label()),
            ));
        }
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
            let spend = crate::pricing::global().spend(&ready.id);
            if let Some(label) = spend.label() {
                let unknown = match spend.unknown {
                    0 => String::new(),
                    1 => " · 1 call could not be priced".into(),
                    n => format!(" · {n} calls could not be priced"),
                };
                rows.push(("spent".into(), format!("{label}{unknown}")));
            }
            rows.push(("session".into(), ready.id.to_string()));
            rows.push(("sandbox".into(), ready.sandbox.clone()));
            if let Some(path) = &ready.base.file {
                rows.push((
                    "system".into(),
                    format!("{} (replaces rho's own)", path.display()),
                ));
            }
            for path in &ready.files {
                rows.push(("instructions".into(), path.display().to_string()));
            }
            if !ready.skills.is_empty() {
                rows.push(("skills".into(), ready.skills.names().join(", ")));
            }
            rows.push(("providers".into(), ready.connections.label()));
            if matches!(
                ready.connections.get(Kind::OpenAi),
                Some(Connection::ChatGpt(_))
            ) {
                rows.push(("usage".into(), manifatura::auth::openai::USAGE_URL.into()));
            }
        }
        rows
    }
}

/// A tool's result, as a test's events carry it.
#[cfg(test)]
pub(crate) fn tool_result(output: impl Into<String>, is_error: bool) -> manifatura::ToolResult {
    match is_error {
        true => manifatura::ToolResult::error(output),
        false => manifatura::ToolResult::ok(output),
    }
}

#[cfg(test)]
mod tests {
    use super::tasks::Task;
    use super::*;

    #[tokio::test]
    async fn model_commands_say_they_wait_while_connecting() {
        for command in ["/models", "/effort"] {
            let mut app = loading_app();
            app.command(command).await;
            let said: Vec<_> = app
                .view
                .take_committed()
                .into_iter()
                .filter_map(|item| match item {
                    Item::Notice(_, text) => Some(text),
                    _ => None,
                })
                .collect();
            assert!(said.is_empty(), "{command}");
            assert!(rendered(&mut app, 80, 8).contains("Still connecting"));
        }
    }

    pub(super) fn loading_app() -> App {
        App::new(PathBuf::from("."), &test_options(), &UiOptions::default())
    }

    /// A fresh directory for a workspace, under the system's temporary one and named for the test, and its session
    /// store.
    fn temp_workspace(name: &str) -> (PathBuf, Arc<manifatura::store::JsonlStore>) {
        let dir = std::env::temp_dir().join(format!("rho-{name}-{}", SessionId::new()));
        let store = Arc::new(manifatura::store::JsonlStore::new(dir.join("sessions")).unwrap());
        (dir, store)
    }

    /// The workspace at `dir` prepared as at start, with MCP `servers`, on `connection`.
    async fn prepare(
        dir: &std::path::Path,
        store: Arc<manifatura::store::JsonlStore>,
        options: ChatOptions,
        servers: Vec<(String, crate::mcp::Entry)>,
        connections: Connections,
    ) -> Prepared {
        crate::agent::prepare(dir.to_path_buf(), store, options, servers, Ok(connections))
            .await
            .unwrap()
    }

    /// An API key that is never sent.
    fn unused_key() -> Connections {
        Connections::of(vec![Connection::Key {
            kind: Kind::OpenAi,
            key: "unused".into(),
            environment: false,
        }])
    }

    /// An app with its workspace open and no provider connected, its screen empty; and the workspace's
    /// directory, to remove at the end.
    async fn ready_app(name: &str) -> (App, PathBuf) {
        let (dir, store) = temp_workspace(name);
        let mut app = App::new(dir.clone(), &test_options(), &UiOptions::default());
        let prepared = prepare(&dir, store, test_options(), vec![], Connections::default()).await;
        app.ready(prepared).await.unwrap();
        app.view.take_committed();
        (app, dir)
    }

    #[tokio::test]
    async fn a_new_session_starts_from_system_md_as_it_is_now() {
        let (mut app, dir) = ready_app("system-md").await;
        let config = dir.join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join(crate::agent::SYSTEM_FILE), "You are terse.").unwrap();
        let ready = app.ready.as_mut().unwrap();
        let (problem, changed) = ready.refresh_base(&config);
        assert!(problem.is_none());
        assert!(changed.is_some_and(|base| base.file.is_some()));
        assert!(ready.agent.instructions().starts_with("You are terse."));
        assert!(
            app.status()
                .iter()
                .any(|(name, value)| name == "system" && value.contains("replaces rho's own"))
        );

        // Unchanged, nothing to rebuild; removed, rho's own again.
        let ready = app.ready.as_mut().unwrap();
        assert!(ready.refresh_base(&config).1.is_none());
        std::fs::remove_file(config.join(crate::agent::SYSTEM_FILE)).unwrap();
        assert!(
            ready
                .refresh_base(&config)
                .1
                .is_some_and(|base| base.file.is_none())
        );
        assert!(ready.agent.instructions().starts_with("You are rho"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What `app` shows on a `width` by `height` screen.
    pub(super) fn rendered(app: &mut App, width: u16, height: u16) -> String {
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        term.draw(|f| app.draw_screen(f)).unwrap();
        term.backend().to_string()
    }

    fn test_options() -> ChatOptions {
        ChatOptions {
            resume_latest: false,
            resume: None,
            model: Some("gpt-test".into()),
            effort: Some(Effort::High),
            default_model: None,
            default_effort: None,
            rules: Default::default(),
            compat: Vec::new(),
            skill_dirs: Vec::new(),
            command_env: Default::default(),
            notices: Vec::new(),
            context_window: None,
        }
    }

    #[tokio::test]
    async fn command_bar_stays_open_without_matches_until_escape() {
        let mut app = loading_app();
        app.history.push("previous message".into());
        app.input(Input::Paste("/help".into())).await;
        assert!(app.commanding());
        app.key(KeyEvent::from(KeyCode::Char('z'))).await;
        assert!(rendered(&mut app, 100, 24).contains("No matching suggestions"));
        app.key(KeyEvent::from(KeyCode::Up)).await;
        assert_eq!(app.text(), "/helpz");
        app.key(KeyEvent::from(KeyCode::Backspace)).await;
        assert!(app.commanding());
        assert!(!app.completions().is_empty());
        app.key(KeyEvent::from(KeyCode::Char('z'))).await;
        app.key(KeyEvent::from(KeyCode::Esc)).await;
        assert!(!app.commanding());
        assert_eq!(app.text(), "/helpz");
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
        use manifatura::{Agent, Runtime, Store, Tool, testing::ScriptedProvider};
        use serde_json::json;

        for resumed in [false, true] {
            for deferred in [false, true] {
                let (dir, store) = temp_workspace("startup-tools");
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
                let mut app = App::new(dir.clone(), &options, &UiOptions::default());
                let servers = vec![
                    ("lookup".into(), Entry::default()),
                    ("slow".into(), Entry::default()),
                ];
                let mut ready = prepare(&dir, store.clone(), options, servers, unused_key()).await;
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
                        guidance: crate::mcp::Guidance::All,
                        description: None,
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
                        guidance: crate::mcp::Guidance::All,
                        description: None,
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
        use tokio::sync::oneshot;

        let (dir, store) = temp_workspace("startup");
        let agents = dir.join(crate::agent::PROJECT_AGENTS);
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("startup-review.md"),
            "---\nname: startup-review\ndescription: Reviews changes.\n---\nReview changes.\n",
        )
        .unwrap();
        let mut options = test_options();
        options.model = Some("openai/custom-model".into());
        let mut app = App::new(dir.clone(), &options, &UiOptions::default());
        let (finish, waiting) = oneshot::channel();
        let task = app.opening_mcp.spawn(async { waiting.await.unwrap() });
        app.opening_servers.insert(task.id(), ("slow".into(), task));
        let servers = vec![("slow".into(), Entry::default())];
        let prepared = prepare(&dir, store, options, servers, unused_key()).await;
        let from_menu = SessionId::from("menu-session");
        let from_palette = SessionId::from("palette-session");
        for id in [&from_menu, &from_palette] {
            let saved = prepared.runtime.session(&prepared.agent, id.clone());
            saved.set_label(id.as_str()).await.unwrap();
        }
        // Seed history separately so the test never sends a real provider request.
        let offline = manifatura::Runtime::builder()
            .store(prepared.store.clone())
            .provider(manifatura::providers::Models::new())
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
        assert_eq!(app.startup_readiness(), StartupReadiness::WaitingForMcp);
        assert!(matches!(
            app.server("slow").unwrap().status,
            Status::Starting
        ));

        let enter = KeyEvent::from(KeyCode::Enter);
        app.input.insert_str("/sessions");
        app.key(enter).await;
        assert!(app.session_pick().is_some());
        app.session_pick_mut().unwrap().search.query = from_menu.to_string();
        app.key(enter).await;
        assert_eq!(app.ready.as_ref().unwrap().id, from_menu);

        app.key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL))
            .await;
        assert!(matches!(app.modal, Some(Modal::Listing(_))));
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
        assert!(before.contains("Waiting for MCP servers…"));

        app.command("/startup-review blocked task").await;
        assert_eq!(app.text(), "/startup-review blocked task");
        assert!(app.exploring.is_none());
        assert!(app.abort.is_none());
        assert!(app.pending_message.is_none());
        assert!(screen(&mut term, &mut app).contains("Waiting for MCP servers; message not sent"));
        app.input = composer();

        app.input.insert_str("/startup-review draft task");
        app.key(enter).await;
        assert!(app.text().is_empty());
        assert!(app.exploring.is_none());
        assert!(screen(&mut term, &mut app).contains("Queued · Waiting for MCP servers"));

        app.input = composer();
        app.input.insert_str("unfinished draft");
        app.key(KeyEvent::from(KeyCode::Left)).await;
        app.key(enter).await;
        assert_eq!(app.text(), "unfinished draft");
        assert_eq!(
            app.pending_message,
            Some(PendingMessage::ForSession {
                id: from_palette.clone(),
                text: "/startup-review draft task".into(),
            })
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
        assert_eq!(app.startup_readiness(), StartupReadiness::Ready);
        assert!(app.can_send());
        assert_eq!(app.ready.as_ref().unwrap().id, from_palette);
        assert!(app.abort.is_none());
        let after = screen(&mut term, &mut app);
        assert!(after.contains("saved question"));
        assert!(after.contains("slow server failed"));
        assert!(!after.contains("Waiting for MCP servers…"));
        assert!(matches!(
            app.server("slow").unwrap().status,
            Status::Failed(_)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn workspace_mcp_disable_ignores_late_startup_and_reconnect_results() {
        use crate::mcp::{Entry, Status};
        use crate::ui::mcp::{Outcome, Scope, lifecycle::McpEvent};

        let (dir, store) = temp_workspace("mcp-cancel");
        let options = test_options();
        let mut app = App::new(dir.clone(), &options, &UiOptions::default());
        let servers = vec![("slow".into(), Entry::default())];
        let mut prepared = prepare(&dir, store, options, servers, Connections::default()).await;
        prepared.config_path = dir.join("config.toml");
        app.ready = Some(prepared);
        let initial = app.opening_mcp.spawn(std::future::pending());
        let initial_id = initial.id();
        app.opening_servers
            .insert(initial_id, ("slow".into(), initial));
        let retry = tokio::spawn(std::future::pending::<()>());
        app.reconnecting_servers
            .insert("slow".into(), retry.abort_handle());

        app.mcp_outcome(Outcome::Disable("slow".into(), Scope::Workspace, true))
            .await;
        assert!(app.opening_servers.is_empty() && app.reconnecting_servers.is_empty());
        let late = || Status::Failed("stale result".into());
        app.initial_mcp_finished(Ok((initial_id, late())));
        app.mcp_event(McpEvent::Started("slow".into(), retry.id(), late()))
            .await;
        let server = app.server("slow").unwrap();
        assert!(matches!(server.status, Status::Disabled));
        assert_eq!(server.availability.label(), "Off here");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn first_enter_queues_without_waiting_for_model_discovery() {
        use crate::provider::fake;
        let fake = fake::serve(
            "test",
            16_384,
            vec![(vec![serde_json::json!({"content":"ok"})], "stop")],
        )
        .await;
        let server = Server::new(&fake.url, None).unwrap();
        let connections = Connections::of(vec![Connection::Server(server)]);
        let (dir, store) = temp_workspace("model-discovery");
        let mut options = test_options();
        options.model = Some("server/test".into());
        let mut app = App::new(dir.clone(), &options, &UiOptions::default());
        let prepared = prepare(&dir, store, options, vec![], connections).await;
        app.named.insert(prepared.id.clone());
        app.ready(prepared).await.unwrap();

        let request = app.discovering.replace(Box::pin(std::future::pending()));
        app.input.insert_str("hello");
        let enter = KeyEvent::from(KeyCode::Enter);
        tokio::time::timeout(Duration::from_secs(1), app.key(enter))
            .await
            .unwrap();
        assert!(app.text().is_empty());
        app.send_pending().await;
        assert!(app.pending_message.is_some());
        app.key(KeyEvent::from(KeyCode::Char('x'))).await;
        app.key(enter).await;
        assert_eq!(app.text(), "x");

        app.discovered(request.unwrap().await);
        app.send_pending().await;
        app.send_pending().await;
        assert!(app.pending_message.is_none());
        assert_eq!(app.text(), "x");
        let session = app.ready.as_ref().unwrap().session();
        let history = session.history().await.unwrap();
        assert_eq!(history.first().unwrap().text(), "hello");
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn readiness_rechecks_overlapping_operations_and_recovers_the_prompt() {
        let (dir, store) = temp_workspace("readiness");
        let mut options = test_options();
        options.model = Some("openai/custom-model".into());
        let mut app = App::new(dir.clone(), &options, &UiOptions::default());
        let prepared = prepare(&dir, store, options, vec![], unused_key()).await;
        app.ready(prepared).await.unwrap();
        app.login = Some(tokio::spawn(std::future::pending()));
        app.input.insert_str("first");
        app.submit_input().await;
        assert!(app.text().is_empty());
        assert!(app.pending_message.is_some());

        app.discovering = Some(Box::pin(std::future::pending()));
        app.login.take().unwrap().abort();
        app.send_pending().await;
        assert!(app.pending_message.is_some());
        app.input.insert_str("new draft");
        app.model.clear();
        app.discovered((vec![], vec!["offline".into()]));
        app.send_pending().await;
        assert!(app.pending_message.is_none());
        assert_eq!(app.text(), "new draft");
        assert_eq!(app.history.last().unwrap(), "first");
        assert!(app.abort.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cancelling_sign_in_recovers_the_waiting_prompt() {
        let (dir, store) = temp_workspace("cancel-login");
        let mut options = test_options();
        options.model = Some("openai/custom-model".into());
        let mut app = App::new(dir.clone(), &options, &UiOptions::default());
        let prepared = prepare(&dir, store, options, vec![], unused_key()).await;
        app.ready(prepared).await.unwrap();
        app.login = Some(tokio::spawn(std::future::pending()));
        app.input.insert_str("keep this");
        app.submit_input().await;
        assert!(app.pending_message.is_some());
        app.command("/connect").await;
        app.send_pending().await;
        assert!(app.pending_message.is_none());
        assert!(app.login.is_none());
        assert_eq!(app.text(), "keep this");
        assert!(app.abort.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn explicit_api_model_works_without_loading_the_inventory() {
        let (dir, store) = temp_workspace("explicit");
        let mut options = test_options();
        options.model = Some("openai/custom-model".into());
        let mut app = App::new(dir.clone(), &options, &UiOptions::default());
        let prepared = prepare(&dir, store, options, vec![], unused_key()).await;
        app.ready(prepared).await.unwrap();
        assert!(app.discovering.is_none());
        assert!(app.can_send());
        assert_eq!(app.model, "openai/custom-model");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn offline_resume_keeps_history_and_an_unsent_draft() {
        use manifatura::{Agent, Runtime};
        let id = SessionId::new();
        let (dir, store) = temp_workspace("offline");
        let rt = Runtime::builder()
            .store(store.clone())
            .provider(manifatura::providers::Models::new())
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
        let mut app = App::new(dir.clone(), &options, &UiOptions::default());
        let prepared = prepare(&dir, store, options, vec![], Connections::default()).await;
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
        assert!(matches!(app.modal, Some(Modal::Connect(_))));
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
    async fn a_screen_that_falls_behind_reads_the_session_again() {
        use manifatura::{Runtime, testing::ScriptedProvider};
        let (dir, store) = temp_workspace("resync");
        let mut app = App::new(dir.clone(), &test_options(), &UiOptions::default());
        let mut ready = prepare(&dir, store.clone(), test_options(), vec![], unused_key()).await;
        ready.runtime = Runtime::builder()
            .store(store.clone())
            .env(ready.env.clone())
            .provider(ScriptedProvider::new().text("the whole answer"))
            .build();
        // Only the conversation calls the scripted provider, not the background titler.
        app.named.insert(ready.id.clone());
        app.ready(ready).await.unwrap();
        app.view.take_committed();
        app.background.insert(7);

        app.send("hello".into(), "hello".into()).await;
        app.view.apply(&Event::TurnStarted { turn: "t".into() });
        assert!(app.view.is_busy() && app.abort.is_some());
        // The turn runs to its end while the screen reads none of it, through a receiver too small to keep up.
        let (tx, rx) = broadcast::channel(2);
        app.events = Some(rx);
        let session = app.ready.as_ref().unwrap().session();
        tokio::time::timeout(Duration::from_secs(10), session.history())
            .await
            .unwrap()
            .unwrap();
        for _ in 0..3 {
            tx.send(Event::TurnStarted { turn: "t".into() }).unwrap();
        }
        let received = app.events.as_mut().unwrap().recv().await;
        assert!(matches!(
            received,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
        app.session_event(received).await;

        assert!(!app.view.is_busy(), "the turn's end was among the missed");
        assert!(app.abort.is_none());
        let shown = format!("{:?}", app.view.take_committed());
        assert!(
            shown.contains("hello") && shown.contains("the whole answer"),
            "{shown}"
        );
        assert!(!shown.contains("Notice"), "{shown}");
        assert!(rendered(&mut app, 80, 8).contains("Conversation refreshed"));

        // The commands' receiver falls behind too: a command exec no longer keeps is dropped, with no notice.
        app.resync_commands().await;
        assert!(app.background.is_empty());
        assert!(app.view.take_committed().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A model that calls `read` on its first step, and on its second waits for `gate` before it answers.
    #[derive(Clone)]
    struct Gated {
        steps: Arc<std::sync::atomic::AtomicUsize>,
        gate: Arc<tokio::sync::Notify>,
    }

    impl manifatura::Provider for Gated {
        fn stream(
            &self,
            _: manifatura::ModelRequest,
            _: manifatura::Abort,
        ) -> manifatura::BoxStream<'static, manifatura::StreamEvent> {
            use futures_util::StreamExt;
            use manifatura::{Content, Message, Response, Role, StopReason, StreamEvent, Usage};
            let step = self.steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let gate = self.gate.clone();
            let done = |content, stop| {
                StreamEvent::Done(Response {
                    message: Message::new(Role::Assistant, content),
                    stop,
                    usage: Usage::default(),
                })
            };
            if step == 0 {
                let call = Content::ToolCall {
                    id: "call-1".into(),
                    name: "read".into(),
                    input: serde_json::json!({"path": "f.txt"}),
                };
                return futures_util::stream::iter([done(vec![call], StopReason::ToolUse)]).boxed();
            }
            futures_util::stream::once(async move { gate.notified().await })
                .flat_map(move |()| {
                    futures_util::stream::iter([
                        StreamEvent::MessageStarted { phase: None },
                        StreamEvent::TextDelta("the end".into()),
                        done(vec![Content::text("the end")], StopReason::Stop),
                    ])
                })
                .boxed()
        }

        fn default_model(&self) -> Option<String> {
            Some("gated".into())
        }
    }

    #[tokio::test]
    async fn a_screen_that_falls_behind_during_a_turn_shows_each_message_once() {
        use manifatura::Runtime;
        let (dir, store) = temp_workspace("resync-running");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "contents").unwrap();
        let provider = Gated {
            steps: Arc::default(),
            gate: Arc::default(),
        };
        let mut app = App::new(dir.clone(), &test_options(), &UiOptions::default());
        let mut ready = prepare(&dir, store.clone(), test_options(), vec![], unused_key()).await;
        ready.runtime = Runtime::builder()
            .store(store.clone())
            .env(ready.env.clone())
            .provider(provider.clone())
            .build();
        app.named.insert(ready.id.clone());
        app.ready(ready).await.unwrap();
        app.view.take_committed();

        app.send("hello".into(), "hello".into()).await;
        // The turn read the file and waits on its second step, while the screen read none of its events.
        while provider.steps.load(std::sync::atomic::Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut real = app.events.take().unwrap();
        let mut sent = Vec::new();
        while let Ok(event) = real.try_recv() {
            sent.push(event);
        }
        assert!(
            sent.iter().any(|e| matches!(e, Event::ActionResult { .. })),
            "{sent:?}"
        );
        // A receiver too small to keep up: what it kept is already stored.
        let (tx, rx) = broadcast::channel(4);
        app.events = Some(rx);
        for event in sent {
            tx.send(event).unwrap();
        }
        let received = app.events.as_mut().unwrap().recv().await;
        assert!(matches!(
            received,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
        app.session_event(received).await;
        assert!(
            app.view.is_busy() && app.abort.is_some(),
            "the turn runs on"
        );

        // The events it kept, and the turn's newer ones as they come.
        provider.gate.notify_one();
        loop {
            while let Ok(event) = real.try_recv() {
                tx.send(event).unwrap();
            }
            match tokio::time::timeout(
                Duration::from_millis(50),
                app.events.as_mut().unwrap().recv(),
            )
            .await
            {
                Ok(received) => app.session_event(received).await,
                Err(_) if !app.view.is_busy() => break,
                Err(_) => {}
            }
        }

        assert!(app.abort.is_none(), "the turn ended");
        let shown = format!("{:?}", app.view.take_committed());
        assert_eq!(shown.matches("the end").count(), 1, "{shown}");
        assert_eq!(shown.matches("f.txt").count(), 1, "{shown}");
        assert_eq!(shown.matches("hello").count(), 1, "{shown}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn opening_a_session_takes_up_its_last_rewind() {
        let (mut app, dir) = ready_app("recall-rewind").await;
        let id = app.ready.as_ref().unwrap().id.clone();
        // A rewind of the conversation recorded, which never moved it: rho stopped partway.
        let session = app.ready.as_ref().unwrap().session();
        session
            .append_custom(
                ops::KIND,
                serde_json::json!({"undo": {"leaf": null}, "target": {"leaf": "gone"}}),
            )
            .await
            .unwrap();
        drop(session);

        app.new_session();
        assert!(app.undo.is_none(), "a new session has no rewind to undo");
        assert!(app.show_session(id.clone()).await);
        assert_eq!(
            app.undo,
            Some(ops::Target {
                leaf: Some(None),
                tree: None
            })
        );
        let shown = format!("{:?}", app.view.take_committed());
        assert!(shown.contains("stopped partway"), "{shown}");

        // A message sent after it ends its undo, now and once the session is opened again.
        app.prompt("next".into()).await;
        assert!(app.undo.is_none());
        let session = app.ready.as_ref().unwrap().session();
        let _ = tokio::time::timeout(Duration::from_secs(10), session.history()).await;
        drop(session);
        app.new_session();
        assert!(app.show_session(id).await);
        assert!(app.undo.is_none());
        let shown = format!("{:?}", app.view.take_committed());
        assert!(!shown.contains("stopped partway"), "{shown}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Replies once, with what the call cost as the provider reports it.
    struct Billed;

    impl manifatura::Provider for Billed {
        fn stream(
            &self,
            _: manifatura::ModelRequest,
            _: manifatura::Abort,
        ) -> manifatura::BoxStream<'static, manifatura::StreamEvent> {
            use futures_util::StreamExt;
            use manifatura::{Content, Message, Response, Role, StopReason, StreamEvent, Usage};
            futures_util::stream::iter([
                StreamEvent::MessageStarted { phase: None },
                StreamEvent::TextDelta("done".into()),
                StreamEvent::Done(Response {
                    message: Message::new(Role::Assistant, vec![Content::text("done")]),
                    stop: StopReason::Stop,
                    usage: Usage {
                        input: 1_000,
                        output: 20,
                        cost: Some(1_200_000_000),
                        ..Usage::default()
                    },
                }),
            ])
            .boxed()
        }
    }

    #[tokio::test]
    async fn a_turn_shows_its_model_time_and_cost_under_it_and_its_session_keeps_the_cost() {
        use manifatura::Runtime;
        let (dir, store) = temp_workspace("turn-cost");
        let mut app = App::new(dir.clone(), &test_options(), &UiOptions::default());
        let mut ready = prepare(&dir, store.clone(), test_options(), vec![], unused_key()).await;
        ready.runtime = Runtime::builder()
            .store(store.clone())
            .env(ready.env.clone())
            .provider(Billed)
            .build();
        app.named.insert(ready.id.clone());
        app.ready(ready).await.unwrap();
        app.view.take_committed();

        app.send("hello".into(), "hello".into()).await;
        // The prompt is queued before its turn starts: wait for the turn to start, then end.
        let mut started = false;
        loop {
            match tokio::time::timeout(Duration::from_secs(10), app.events.as_mut().unwrap().recv())
                .await
            {
                Ok(received) => app.session_event(received).await,
                Err(_) => panic!("the turn did not end"),
            }
            if app.view.is_busy() {
                started = true;
            } else if started {
                break;
            }
        }
        let shown = app.view.take_committed();
        let line = shown
            .iter()
            .find_map(|item| match item {
                Item::Facts(line) => Some(line.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{shown:?}"));
        assert!(line.starts_with("openai/gpt-test · "), "{line}");
        assert!(line.ends_with(" · $0.0012"), "{line}");
        // What the session spent, in the footer and /status.
        let screen = rendered(&mut app, 160, 6);
        assert!(screen.contains("$0.0012"), "{screen}");
        assert!(
            app.status()
                .iter()
                .any(|(name, value)| name == "spent" && value == "$0.0012"),
            "{:?}",
            app.status()
        );

        // Its cost is in the session, and shows under the turn when it is opened again.
        let ready = app.ready.as_ref().unwrap();
        let entries = ready.session().entries().await.unwrap();
        assert_eq!(crate::pricing::saved(&entries), [Some(1_200_000_000)]);
        let history = manifatura::Entry::history(&entries);
        let mut view = View::new();
        restore_view(
            &mut view,
            ready,
            &ready.id,
            Ok::<_, String>(entries),
            &history,
        )
        .await;
        let replayed = view.take_committed();
        assert!(
            matches!(replayed.last(), Some(Item::Facts(again)) if again.ends_with("$0.0012")),
            "{replayed:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_turn_runs_through_an_openai_compatible_server() {
        use crate::provider::{Server, fake};
        use serde_json::json;
        let (mut app, dir) = ready_app("server-turn").await;
        // Only the conversation calls the server, not the background titler.
        let id = app.ready.as_ref().unwrap().id.clone();
        app.named.insert(id);
        std::fs::write(dir.join("f.txt"), "the contents\n").unwrap();
        let fake = fake::serve(
            "qwen3.5-9b",
            16_384,
            vec![
                (
                    vec![
                        json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                        "function": {"name": "read", "arguments": "{\"path\":\"f.txt\"}"}}]}),
                    ],
                    "tool_calls",
                ),
                (vec![json!({"content": "It says: the contents."})], "stop"),
            ],
        )
        .await;
        let server = Server::new(&fake.url, None).unwrap();
        app.use_server(server).await;
        // Even its only model is not chosen for you.
        assert_eq!(app.model, "openai/gpt-test");
        let screen = rendered(&mut app, 120, 8);
        assert!(screen.contains("Connected · 1 model · /models"), "{screen}");
        assert!(!screen.contains("qwen"), "{screen}");
        app.use_model("server/qwen3.5-9b".into(), None).await;
        let changes = app.view.take_committed();
        assert!(
            !changes
                .iter()
                .any(|i| matches!(i, Item::Notice(Level::Info, _))),
            "{changes:?}"
        );
        let screen = rendered(&mut app, 120, 8);
        assert!(
            screen.lines().last().unwrap().contains("qwen3.5-9b"),
            "{screen}"
        );

        app.send("what does f.txt say?".into(), "what does f.txt say?".into())
            .await;
        let session = app.ready.as_ref().unwrap().session();
        let history = tokio::time::timeout(Duration::from_secs(20), session.history())
            .await
            .unwrap()
            .unwrap();
        let texts: Vec<String> = history.iter().map(|m| m.text()).collect();
        assert_eq!(texts.last().unwrap(), "It says: the contents.", "{texts:?}");
        let requests = fake.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["model"], "qwen3.5-9b");
        // No effort is sent until one is chosen for the server: a model's template may refuse one it doesn't know.
        assert!(
            requests[0].get("reasoning_effort").is_none(),
            "{}",
            requests[0]
        );
        // The file's contents went back to the model as the call's result.
        let second = requests[1]["messages"].to_string();
        assert!(second.contains("the contents"), "{second}");

        app.use_model("server/qwen3.5-9b".into(), Some(Effort::Low))
            .await;
        app.send("again".into(), "again".into()).await;
        tokio::time::timeout(Duration::from_secs(20), session.history())
            .await
            .unwrap()
            .unwrap();
        let requests = fake.requests.lock().unwrap().clone();
        assert_eq!(requests[2]["reasoning_effort"], "low");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_session_another_rho_holds_says_so() {
        use manifatura::{Agent, Runtime, testing::ScriptedProvider};
        let (mut app, dir) = ready_app("held").await;
        let id = app.ready.as_ref().unwrap().id.clone();
        // Another process's store, which takes the session first.
        let other = Arc::new(manifatura::store::JsonlStore::new(dir.join("sessions")).unwrap());
        let held = Runtime::builder()
            .store(other)
            .provider(ScriptedProvider::new())
            .build()
            .session(&Agent::new("other"), id.clone());
        held.set_label("theirs").await.unwrap();

        app.send("hello".into(), "hello".into()).await;
        let shown = format!("{:?}", app.view.take_committed());
        assert!(shown.contains("open in another rho"), "{shown}");

        assert!(!app.show_session(id).await);
        let shown = format!("{:?}", app.view.take_committed());
        assert!(shown.contains("/new starts a fresh one"), "{shown}");
        drop(held);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_model_chosen_before_anything_is_sent_is_recorded_with_the_first_message() {
        use manifatura::Store;
        let (mut app, dir) = ready_app("choose-first").await;
        let store = app.ready.as_ref().unwrap().store.clone();
        // A session read before anything is sent may have its header stored: that does not count as sent.
        app.ready
            .as_ref()
            .unwrap()
            .session()
            .history()
            .await
            .unwrap();
        app.use_model("other-model".into(), Some(Effort::High))
            .await;
        assert_eq!(app.model, "other-model");
        let id = app.ready.as_ref().unwrap().id.clone();
        assert!(
            store
                .load(&id)
                .await
                .unwrap()
                .iter()
                .all(|e| !matches!(e.record, manifatura::Record::ModelChange { .. })),
            "choosing records nothing"
        );

        app.prompt("hello".into()).await;
        let entries = store.load(&id).await.unwrap();
        assert!(
            entries.iter().any(|e| matches!(
                &e.record,
                manifatura::Record::ModelChange { model: Some(m), .. } if m == "other-model"
            )),
            "{entries:?}"
        );
        assert!(
            entries.iter().any(|e| matches!(
                &e.record,
                manifatura::Record::ModelChange {
                    reasoning: Some(Some(Effort::High)),
                    ..
                }
            )),
            "{entries:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    async fn app_with_background_command() -> (App, PathBuf) {
        let (mut app, dir) = ready_app("command-exit").await;
        app.background.insert(42);
        (app, dir)
    }

    #[tokio::test]
    async fn quitting_with_work_running_asks_and_esc_stops_it() {
        let (mut app, dir) = app_with_background_command().await;
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        app.key(ctrl_d).await;
        assert!(!app.quit);
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        let screen = rendered(&mut app, 80, 24);
        assert!(
            screen.contains("1 background command will stop."),
            "{screen}"
        );
        assert!(screen.contains("Enter/y Quit"), "{screen}");
        app.key(KeyEvent::from(KeyCode::Esc)).await;
        assert!(!app.quit && app.modal.is_none());

        app.command("/exit").await;
        assert!(!app.quit && matches!(app.modal, Some(Modal::Confirm(_))));
        app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
            .await;
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        app.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .await;
        assert!(app.quit);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn quitting_when_idle_does_not_ask() {
        let (mut app, dir) = ready_app("quit-idle").await;
        app.command("/exit").await;
        assert!(app.quit && app.modal.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn disconnecting_a_provider_asks_and_esc_returns_to_the_ways() {
        let (mut app, dir) = ready_app("disconnect-confirm").await;
        app.ready.as_mut().unwrap().connections = Connections::of(vec![Connection::Key {
            kind: Kind::Anthropic,
            key: "sk-test".into(),
            environment: false,
        }]);
        app.modal = Some(Modal::Connect(Dialog::Ways {
            kind: Kind::Anthropic,
            at: 2,
        }));
        app.input(Input::Key(KeyEvent::from(KeyCode::Enter))).await;
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        let screen = rendered(&mut app, 80, 24);
        assert!(screen.contains("Enter/y Disconnect"), "{screen}");
        assert!(screen.contains("n/Esc cancel"), "{screen}");
        app.key(KeyEvent::from(KeyCode::Esc)).await;
        assert!(matches!(
            app.modal,
            Some(Modal::Connect(Dialog::Ways {
                kind: Kind::Anthropic,
                at: 2
            }))
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn rewinding_files_asks_and_esc_returns_to_the_rewind_options() {
        let (mut app, dir) = ready_app("rewind-confirm").await;
        let point = super::rewind::Point {
            id: "m".into(),
            parent: Some("p".into()),
            text: "fix the bug".into(),
            tree: Some("snap".into()),
        };
        app.modal = Some(Modal::Rewind(Rewind::new(vec![point])));
        app.key(KeyEvent::from(KeyCode::Enter)).await;
        app.key(KeyEvent::from(KeyCode::Enter)).await;
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        let screen = rendered(&mut app, 80, 24);
        assert!(screen.contains("Enter/y Rewind"), "{screen}");
        app.key(KeyEvent::from(KeyCode::Esc)).await;
        assert!(matches!(app.modal, Some(Modal::Rewind(_))));
        assert!(app.rewinding.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn background_command_exit_from_another_session_is_ignored() {
        let (mut app, dir) = app_with_background_command().await;
        app.command_event(ExecEvent::Exited {
            session: SessionId::new(),
            id: 42,
            code: 1,
        })
        .await;

        assert!(app.background.contains(&42));
        assert!(app.view.take_committed().is_empty());
        assert!(app.abort.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn background_command_exit_updates_transcript_without_waking_during_approval() {
        let (mut app, dir) = app_with_background_command().await;
        let ready = app.ready.as_ref().unwrap();
        let id = ready.id.clone();
        let history = ready.session().history().await.unwrap();
        let mut approval = request("exec_command", serde_json::json!({"cmd": "echo hello"}));
        approval.session = id.clone();
        app.approval(ApprovalEvent::Requested(approval));
        assert_eq!(app.asks.len(), 1);

        app.command_event(ExecEvent::Exited {
            session: id,
            id: 42,
            code: 1,
        })
        .await;

        assert!(!app.background.contains(&42));
        assert!(app.view.take_committed().iter().any(|item| matches!(
            item,
            Item::Notice(Level::Warn, text) if text == "background command 42 exited with code 1"
        )));
        assert_eq!(app.asks.len(), 1);
        assert!(app.abort.is_none());
        assert_eq!(
            app.ready
                .as_ref()
                .unwrap()
                .session()
                .history()
                .await
                .unwrap(),
            history
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn startup_holds_one_message_and_approval_preserves_the_next_draft() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let mut app = loading_app();
        assert_eq!(app.startup_readiness(), StartupReadiness::LoadingWorkspace);
        let mut screen = Terminal::new(TestBackend::new(100, 24)).unwrap();
        screen.draw(|frame| app.draw_screen(frame)).unwrap();
        assert!(screen.backend().to_string().contains("Opening workspace…"));
        app.input(Input::Paste("draft\r\nsecond line".into())).await;
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await;
        assert_eq!(
            app.pending_message,
            Some(PendingMessage::AwaitingWorkspace(
                "draft\nsecond line".into()
            ))
        );
        assert!(app.text().is_empty());
        screen.draw(|frame| app.draw_screen(frame)).unwrap();
        assert!(
            screen
                .backend()
                .to_string()
                .contains("Queued · Opening workspace")
        );
        app.input(Input::Paste("another draft".into())).await;
        app.key(KeyEvent::from(KeyCode::Enter)).await;
        assert_eq!(app.text(), "another draft");
        assert!(app.history.is_empty());

        let input =
            serde_json::json!({"cmd": "npm install", "sandbox_permissions": "require_escalated"});
        app.approval(ApprovalEvent::Requested(
            request("exec_command", input).grants(["exec_command(npm install)"]),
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
        assert!(app.tasks_open().is_some());
        app.input(click(button.x, button.y)).await;
        assert!(app.tasks_open().is_none());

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
            tasks::Ended::Completed,
        ));
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert!(term.backend().to_string().contains("done in 40s"));
        app.input(Input::Key(KeyEvent::from(KeyCode::Esc))).await;
        assert!(app.tasks_open().is_none());
        // Finished, it leaves the strip and ← →; the task list keeps it, and ↓ opens that.
        term.draw(|f| app.draw(f)).unwrap();
        let screen = term.backend().to_string();
        assert!(
            !screen.contains("● main") && !screen.contains("explore"),
            "{screen}"
        );
        assert!(!app.has_agents() && app.strip_rows() == 0);
        app.input(Input::Key(KeyEvent::from(KeyCode::Down))).await;
        assert!(app.tasks_open().is_some() && app.strip.is_none());
    }

    #[tokio::test]
    async fn a_finished_subagent_stays_in_the_transcript_while_another_still_runs_and_is_shown() {
        let (mut app, dir) = app_with_background_command().await;
        app.background.clear();
        let turn = "t1".to_string();
        let parent = app.ready.as_ref().unwrap().id.clone();
        app.view.apply(&Event::TurnStarted { turn: turn.clone() });
        for (call, agent, question) in [
            ("c1", "investigator", "blast radius of the writer"),
            ("c2", "researcher", "prior incidents"),
        ] {
            app.view.apply(&Event::ActionStarted {
                turn: turn.clone(),
                call_id: call.into(),
                name: "task".into(),
                input: serde_json::json!({"agent": agent, "prompt": question, "description": question}),
            });
            app.children.push(Child {
                doing: String::new(),
                id: SessionId::from(format!("{parent}.{agent}-1")),
                status: Default::default(),
                agent: agent.into(),
                label: question.into(),
                started: std::time::Instant::now(),
                finished: None,
            });
        }
        // The investigator finishes; the researcher still runs, so the batch's results are not recorded yet.
        app.view.apply(&Event::ActionResult {
            turn: turn.clone(),
            call_id: "c1".into(),
            name: "task".into(),
            outcome: Ok(crate::ui::tool_result(
                "Fourteen services failed against the writer.",
                false,
            )),
            sent: crate::ui::tool_result("Fourteen services failed against the writer.", false),
            duration_ms: 0,
        });
        app.children[0].finished = Some((std::time::Instant::now(), tasks::Ended::Completed));
        let shown = |app: &mut App, width| rendered(app, width, 30);
        // The finished one is out of the agents strip, so only the transcript can show it.
        let finished = "blast radius of the writer";
        assert!(shown(&mut app, 200).contains(finished));

        // The researcher's own conversation, with the session beside it on a wide screen.
        app.focus(Some(1)).await;
        let beside = shown(&mut app, 200);
        assert!(
            beside.contains(finished),
            "the session beside the researcher keeps it: {beside}"
        );

        // Back to the session, it is still there, and so is what came meanwhile.
        app.main_view()
            .notice(Level::Info, "the researcher's report arrived");
        app.focus(None).await;
        let back = shown(&mut app, 200);
        assert!(back.contains(finished), "back in the session: {back}");
        assert!(back.contains("the researcher's report arrived"), "{back}");

        // On a narrow screen too, where the subagent takes the screen.
        app.focus(Some(1)).await;
        assert!(
            !shown(&mut app, 120).contains(finished),
            "the researcher alone"
        );
        app.focus(None).await;
        assert!(shown(&mut app, 120).contains(finished));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_subagent_shows_beside_the_session_on_a_wide_screen() {
        let mut app = loading_app();
        let mut main = View::new();
        main.push(Item::answer("the session's own answer"));
        let mut child = View::new();
        child.push(Item::answer("what the subagent found"));
        app.view = child;
        app.focused = Some(Focused {
            child: 0,
            session: main,
            transcript: Default::default(),
        });
        let screen = rendered(&mut app, 200, 16);
        let row = screen
            .lines()
            .find(|l| l.contains("the session's own answer"))
            .unwrap_or_else(|| panic!("the session on the left: {screen}"));
        assert!(row.contains('│') && row.find("session's").unwrap() < row.find('│').unwrap());
        assert!(screen.contains("what the subagent found"), "{screen}");
        // Narrow, the subagent takes the screen.
        let screen = rendered(&mut app, 120, 16);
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
            app.focused = target.map(|child| Focused {
                child,
                session: View::new(),
                transcript: Default::default(),
            });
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
        app.view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "1".into(),
            name: "update_plan".into(),
            outcome: Ok(crate::ui::tool_result("Plan updated", false)),
            sent: crate::ui::tool_result("Plan updated", false),
            duration_ms: 0,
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

    #[tokio::test]
    async fn footer_feedback_replaces_then_expires_without_a_transcript_entry() {
        let (mut app, dir) = ready_app("feedback").await;
        app.toggle_auto();
        let before = rendered(&mut app, 80, 8);
        app.command("/unknown").await;
        assert!(rendered(&mut app, 80, 8).contains("Unknown command"));
        app.toast("Copied to clipboard");
        let narrow = rendered(&mut app, 36, 8);
        let footer = narrow.lines().last().unwrap();
        assert!(
            footer.contains("AUTO") && footer.contains("Copied"),
            "{footer}"
        );
        assert!(app.ticking());
        app.toast.as_mut().unwrap().expires = std::time::Instant::now();
        assert_eq!(rendered(&mut app, 80, 8), before);
        assert!(app.toast.is_none());
        app.view.notice(Level::Error, "Copy failed");
        assert!(rendered(&mut app, 80, 8).contains("Copy failed"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn shift_tab_turns_auto_mode_on_and_off_and_the_footer_shows_it_first() {
        let (mut app, dir) = ready_app("auto-key").await;
        let footer = |app: &mut App| {
            let screen = rendered(app, 120, 8);
            screen.lines().last().unwrap_or_default().to_owned()
        };
        assert!(!footer(&mut app).contains("AUTO"));
        app.key(KeyEvent::from(KeyCode::BackTab)).await;
        assert!(app.ready.as_ref().unwrap().auto.on());
        let shown = footer(&mut app);
        assert!(shown.starts_with("\" AUTO  "), "{shown}");
        app.key(KeyEvent::from(KeyCode::BackTab)).await;
        assert!(!app.ready.as_ref().unwrap().auto.on());
        assert!(!footer(&mut app).contains("AUTO"));
        // Not while a completion list is open.
        app.input.insert_str("/se");
        assert!(!app.completions().is_empty());
        app.key(KeyEvent::from(KeyCode::BackTab)).await;
        assert!(!app.ready.as_ref().unwrap().auto.on());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn with_no_model_chosen_none_is_shown() {
        let mut app = loading_app();
        app.model.clear();
        app.sidebar = true;
        let screen = rendered(&mut app, 120, 8);
        assert!(
            !screen.contains("effort") && !screen.contains("· default"),
            "{screen}"
        );
        assert!(app.status().iter().all(|(name, _)| name != "model"));
    }

    #[test]
    fn the_footer_shortens_the_folder_then_drops_it_then_the_effort() {
        let mut app = loading_app();
        app.place = "~/dev/onatm/manifatura".into();
        let footer = |app: &mut App, width| {
            let screen = rendered(app, width, 8);
            screen.lines().last().unwrap_or_default().to_owned()
        };
        let wide = footer(&mut app, 120);
        assert!(
            wide.contains("gpt-test · high effort · ~/dev/onatm/manifatura"),
            "{wide}"
        );
        let narrower = footer(&mut app, 82);
        assert!(narrower.contains("· …/manifatura"), "{narrower}");
        let narrow = footer(&mut app, 70);
        assert!(
            !narrow.contains("manifatura") && narrow.contains("high effort"),
            "{narrow}"
        );
        let narrowest = footer(&mut app, 55);
        assert!(
            !narrowest.contains("effort") && narrowest.contains("gpt-test"),
            "{narrowest}"
        );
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
        app.modal = Some(Modal::Tasks(Tasks::default()));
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
                finished: (i % 2 == 0).then(|| (now - secs(10 + i * 10), tasks::Ended::Completed)),
            });
        }
        app.children.push(Child {
            doing: String::new(),
            id: SessionId::from("s.8"),
            status: Default::default(),
            agent: "a8".into(),
            label: String::new(),
            started: now - secs(700),
            finished: Some((now - secs(1), tasks::Ended::Aborted)),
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
                finished: Some((now, tasks::Ended::Completed)),
            });
        }
        let shown = app.panel_list(false);
        assert_eq!(shown.len(), 4 + 5 + 1, "{shown:?}");
        assert_eq!(shown[9], Task::Earlier(2));
        assert_eq!(app.panel_list(true).len(), 11);

        // Enter on the row shows the rest.
        app.modal = Some(Modal::Tasks(Tasks {
            search: palette::Search {
                selected: 9,
                ..Default::default()
            },
            ..Tasks::default()
        }));
        assert_eq!(
            app.tasks_key(KeyEvent::from(KeyCode::Enter)),
            Action::Nothing
        );
        assert!(app.tasks_open().unwrap().earlier);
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
        app.modal = Some(Modal::Sessions(Default::default()));
        for _ in 0..20 {
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                .await;
        }
        let mut term = Terminal::new(TestBackend::new(60, 10)).unwrap();
        term.draw(|f| app.draw_screen(f)).unwrap();
        let screen = term.backend().to_string();
        assert!(
            screen.contains("Fix the login redirect")
                && screen.contains("session-10")
                && !screen.contains("session-00"),
            "{screen}"
        );
        app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await;
        assert_eq!(app.session_pick().map(|p| p.search.selected), Some(10));
        // Ctrl-D opens a modal confirmation; unrelated keys are ignored, and n or Esc returns to the picker.
        app.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        let rendered = term.backend().to_string();
        assert!(rendered.contains("session-10"), "{rendered}");
        assert!(rendered.contains("Enter/y Delete"), "{rendered}");
        assert!(rendered.contains("n/Esc cancel"), "{rendered}");
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
            .await;
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        assert_eq!(app.sessions.len(), 12);
        app.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
            .await;
        assert!(matches!(app.modal, Some(Modal::Sessions(_))));
        assert_eq!(app.sessions.len(), 12);
        assert_eq!(app.session_pick().map(|p| p.search.selected), Some(10));
        // Esc also stops the confirmation and goes back to the picker.
        app.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .await;
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        assert!(matches!(app.modal, Some(Modal::Sessions(_))));
        assert_eq!(app.session_pick().map(|p| p.search.selected), Some(10));
        app.input(Input::Paste("ignored in picker".into())).await;
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        assert!(app.session_pick().is_none());
        assert!(app.text().is_empty());
    }

    #[tokio::test]
    async fn rename_saves_a_single_line_and_ignores_a_late_title() {
        let (mut app, dir) = ready_app("rename").await;
        let session = app.ready.as_ref().unwrap().session();
        app.named.insert(session.id().clone());
        app.input(Input::Paste("/ren".into())).await;
        let enter = KeyEvent::from(KeyCode::Enter);
        app.key(enter).await;
        assert!(rendered(&mut app, 80, 24).contains("Rename session"));
        app.input(Input::Paste("  ".into())).await;
        app.key(enter).await;
        assert!(matches!(app.modal, Some(Modal::Rename(_))));
        assert!(session.status().label.is_none());
        app.input(Input::Paste("Résumé\r\nnotes  ".into())).await;
        app.key(enter).await;
        assert!(app.modal.is_none());
        app.apply_title(session, "late title".into()).await;
        app.command("/sessions").await;
        assert_eq!(app.sessions[0].label.as_deref(), Some("Résumé notes"));
        assert_eq!(app.resume_found_for("notes").len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn rename_prefills_the_title_and_preserves_the_draft() {
        let (mut app, dir) = ready_app("rename-draft").await;
        let session = app.ready.as_ref().unwrap().session();
        session.set_label("topic").await.unwrap();
        app.input(Input::Paste("draft".into())).await;
        app.command("/rename").await;
        app.key(KeyEvent::from(KeyCode::Char('s'))).await;
        assert!(rendered(&mut app, 80, 24).contains("topics"));
        app.key(KeyEvent::from(KeyCode::Esc)).await;
        assert_eq!(session.status().label.as_deref(), Some("topic"));
        assert_eq!(app.text(), "draft");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn sessions_picker_starts_fresh_only_when_deleting_the_current_session() {
        use manifatura::Store;

        let (dir, store) = temp_workspace("delete");
        let options = test_options();
        let mut app = App::new(dir.clone(), &options, &UiOptions::default());
        let prepared = prepare(&dir, store.clone(), options, vec![], Connections::default()).await;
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
        app.session_pick_mut().unwrap().search.query = other.to_string();
        app.key(delete).await;
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        app.key(confirm).await;
        assert_eq!(&app.ready.as_ref().unwrap().id, current.id());
        assert_eq!(app.session_pick().map(|p| p.search.selected), Some(0));
        assert!(store.load(&other).await.unwrap().is_empty());

        app.command("/sessions").await;
        app.session_pick_mut().unwrap().search.query = current.id().to_string();
        app.key(delete).await;
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        assert!(
            app.bar_lines(80, 10)
                .unwrap()
                .iter()
                .any(|line| line.to_string().contains("A new session will start."))
        );
        app.key(KeyEvent::from(KeyCode::Esc)).await;
        assert_eq!(&app.ready.as_ref().unwrap().id, current.id());
        assert!(!store.load(current.id()).await.unwrap().is_empty());
        assert!(matches!(app.modal, Some(Modal::Sessions(_))));

        app.key(delete).await;
        // A turn may start after the picker and confirmation were opened.
        app.abort = Some(Abort::new());
        app.key(confirm).await;
        assert_eq!(&app.ready.as_ref().unwrap().id, current.id());
        assert!(!store.load(current.id()).await.unwrap().is_empty());
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        assert!(
            app.bar_lines(80, 10)
                .unwrap()
                .iter()
                .any(|line| line.to_string().contains("Wait for agents before deleting"))
        );
        app.abort = None;

        // The same confirmation goes ahead once the blocker is gone.
        app.key(confirm).await;
        assert_ne!(&app.ready.as_ref().unwrap().id, current.id());
        assert!(app.session_pick().is_none());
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
        assert_eq!(names("/re"), ["/rename", "/rewind"]);
        assert!(completions("/ren", &[], &[], &[])[0].runs);
        assert!(names("/rename title").is_empty());
        assert_eq!(names("/s"), ["/sessions", "/status", "/skills", "/sidebar"]);
        assert_eq!(names("/theme l"), ["/theme light"]);
        assert_eq!(
            names("/"),
            COMMANDS
                .iter()
                .map(|c| if c.argument.is_empty() {
                    c.name.to_string()
                } else {
                    format!("{} ", c.name)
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
