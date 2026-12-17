//! The background tasks: the commands the agent left running and the subagents it started. A panel lists them
//! (`/tasks`, ↓ on an empty composer, or a click on the footer); a command opens to its output as it runs, a
//! subagent to its conversation, shown in place of the session's and followed live. ← → step through the
//! session and its subagents, which the agents strip over the composer lists.
//!
//! Running tasks come first, newest first, then finished ones, the last to finish first; the panel shows the
//! last few finished and keeps the rest behind a row of their own.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Instant, SystemTime};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use manifatura::tools::exec::{ExecEvent, ProcessInfo};
use manifatura::{Error, SessionId};
use ratatui::text::{Line, Span};

use super::theme::agent;
use super::view::{TAIL_LINES, Verbosity, accent, clip, dim};
use super::{App, Level, View, WAKE};

/// How much of a command's output the panel reads, from its end.
const TAIL_BYTES: u64 = 64 * 1024;

/// A subagent this session started, through the task tool or `/name task`.
pub(crate) struct Child {
    pub(crate) id: SessionId,
    pub(crate) agent: String,
    pub(crate) status: manifatura::SessionStatus,
    /// What it was asked, in short.
    pub(crate) label: String,
    pub(crate) started: Instant,
    /// What it is doing now, in a line: its latest call.
    pub(crate) doing: String,
    /// When it ended and how, once it has.
    pub(crate) finished: Option<(Instant, Ended)>,
}

/// How a child's turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Completed,
    Failed,
    Aborted,
}

impl Ended {
    /// How a turn with this result ended.
    pub(crate) fn of(result: &Result<manifatura::TurnStatus, Error>) -> Self {
        match result {
            Ok(_) => Self::Completed,
            Err(Error::Aborted) => Self::Aborted,
            Err(_) => Self::Failed,
        }
    }
}

impl Child {
    pub(crate) fn state(&self) -> String {
        match self.finished {
            None => format!("running {}", duration(self.started.elapsed().as_secs())),
            Some((ended, Ended::Completed)) => {
                format!(
                    "done in {}",
                    duration(ended.duration_since(self.started).as_secs())
                )
            }
            Some((_, Ended::Aborted)) => "stopped".into(),
            Some(_) => "failed".into(),
        }
    }
}

/// One row of the panel.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Task {
    Command(ProcessInfo),
    /// An index into the session's subagents.
    Subagent(usize),
    /// The panel's row for the finished tasks it leaves out, this many.
    Earlier(usize),
}

impl Task {
    /// What stays the same of a task while the list around it changes.
    fn key(&self) -> (u8, u64) {
        match self {
            Task::Command(p) => (0, u64::from(p.id)),
            Task::Subagent(i) => (1, *i as u64),
            Task::Earlier(_) => (2, 0),
        }
    }
}

impl Tasks {
    /// The row selected in `list`: the pinned task's, wherever it is now, else the row the search has.
    fn selected_in(&self, list: &[Task]) -> usize {
        self.pinned
            .and_then(|key| list.iter().position(|t| t.key() == key))
            .unwrap_or(self.search.selected)
            .min(list.len().saturating_sub(1))
    }
}

/// How many finished tasks the panel shows before its "earlier" row.
const FINISHED_SHOWN: usize = 5;

/// The panel, while it is open: the row selected, the command opened, if one is, and whether every finished task
/// shows.
#[derive(Debug, Default)]
pub(crate) struct Tasks {
    /// The search, and the row selected among what it finds.
    pub(crate) search: super::palette::Search,
    /// The task selected, so the highlight stays on it when finishing tasks reorder the list.
    pub(crate) pinned: Option<(u8, u64)>,
    pub(crate) open: Option<u32>,
    pub(crate) earlier: bool,
}

/// What a key or a click in the panel does.
#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    Nothing,
    Close,
    Kill(u32),
    Focus(usize),
}

/// Seconds as people read them: `42s`, `6m 20s`, `2h 5m`. Every duration rho shows reads this way.
pub(crate) fn duration(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}

/// The last `count` lines of the output file at `path`, without terminal escapes, each as the terminal last left
/// it (what follows its last carriage return).
pub(crate) fn tail(path: &Path, count: usize) -> Vec<String> {
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|mut file| {
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))?;
        file.read_to_end(&mut bytes)
    });
    if read.is_err() {
        return Vec::new();
    }
    // Carriage returns first: the escapes' stripping takes them too.
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text
        .lines()
        .map(|line| strip_ansi_escapes::strip_str(line.rsplit('\r').next().unwrap_or_default()))
        .collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    lines.split_off(lines.len().saturating_sub(count))
}

fn command_state(p: &ProcessInfo) -> String {
    match p.exit {
        Some(code) => format!("exited {code}"),
        None => {
            let secs = SystemTime::now()
                .duration_since(p.started)
                .map_or(0, |d| d.as_secs());
            format!("running {}", duration(secs))
        }
    }
}

/// When `instant` was, by the clock.
fn wall(instant: Instant) -> SystemTime {
    SystemTime::now() - instant.elapsed()
}

impl App {
    /// A command left in the background exited. While the agent works, it hears of it before its next step
    /// (the exec hook's note); while it is idle, it is woken to carry on.
    pub(super) async fn command_event(&mut self, event: ExecEvent) {
        let Some(ready) = &self.ready else { return };
        let (session, id, code) = match event {
            // A command a call left running is followed until it exits.
            ExecEvent::Backgrounded { session, id, .. } => {
                if session == ready.id {
                    self.background.insert(id);
                }
                return;
            }
            ExecEvent::Exited {
                session, id, code, ..
            } => (session, id, code),
            _ => return,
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
                .map_or_else(Vec::new, |p| tail(&p.output, TAIL_LINES))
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

    /// After the screen fell behind the commands' events: the exits missed, shown as they would have been, and
    /// the commands exec no longer keeps dropped. Which commands run in the background comes from the session's
    /// events, not these.
    pub(super) async fn resync_commands(&mut self) {
        let Some(ready) = &self.ready else { return };
        let session = ready.id.clone();
        let exited: Vec<(u32, i32)> = ready
            .exec
            .processes(&session)
            .into_iter()
            .filter(|p| self.background.contains(&p.id))
            .filter_map(|p| Some((p.id, p.exit?)))
            .collect();
        self.forget_finished();
        for (id, code) in exited {
            self.command_event(ExecEvent::Exited {
                session: session.clone(),
                id,
                code,
            })
            .await;
        }
    }

    /// Whether an exit in the background starts a turn: only when nothing runs and nobody is being asked.
    fn wakes(&self) -> bool {
        self.ready.is_some()
            && self.login.is_none()
            && !matches!(self.modal, Some(super::Modal::Connect(_)))
            && !self.main_view_ref().is_busy()
            && self.asks.is_empty()
            && self.abort.is_none()
            && self.exploring.is_none()
    }

    /// The subagents in the order ← → and the panel take them: the running ones, newest first, then the finished
    /// ones, the last to finish first.
    pub(super) fn subagent_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.children.len()).collect();
        order.sort_by_key(|&i| {
            let child = &self.children[i];
            match child.finished {
                None => (false, std::cmp::Reverse(child.started)),
                Some((ended, _)) => (true, std::cmp::Reverse(ended)),
            }
        });
        order
    }

    /// Every task: the running commands and subagents, newest first, then the finished ones, the subagents by
    /// when they ended and the commands by when they started, newest first.
    pub(super) fn task_list(&self) -> Vec<Task> {
        let mut commands = self
            .ready
            .as_ref()
            .map(|ready| ready.exec.processes(&ready.id))
            .unwrap_or_default();
        commands.sort_by_key(|p| std::cmp::Reverse(p.started));
        let (running, exited): (Vec<_>, Vec<_>) =
            commands.into_iter().partition(|p| p.exit.is_none());
        let (busy, done): (Vec<usize>, Vec<usize>) = self
            .subagent_order()
            .into_iter()
            .partition(|&i| self.children[i].finished.is_none());
        // The running ones, commands and subagents together, by when they started.
        let mut live: Vec<(SystemTime, Task)> = running
            .into_iter()
            .map(|p| (p.started, Task::Command(p)))
            .chain(
                busy.into_iter()
                    .map(|i| (wall(self.children[i].started), Task::Subagent(i))),
            )
            .collect();
        live.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        live.into_iter()
            .map(|(_, task)| task)
            .chain(done.into_iter().map(Task::Subagent))
            .chain(exited.into_iter().map(Task::Command))
            .collect()
    }

    /// Whether `task` has finished.
    pub(super) fn task_finished(&self, task: &Task) -> bool {
        match task {
            Task::Command(p) => p.exit.is_some(),
            Task::Subagent(i) => self.children[*i].finished.is_some(),
            Task::Earlier(_) => true,
        }
    }

    /// The panel's rows: every running task, then the last few finished, then a row for the rest unless they show.
    pub(super) fn panel_list(&self, earlier: bool) -> Vec<Task> {
        let mut list = self.task_list();
        let running = list.iter().take_while(|t| !self.task_finished(t)).count();
        let finished = list.len() - running;
        if !earlier && finished > FINISHED_SHOWN + 1 {
            list.truncate(running + FINISHED_SHOWN);
            list.push(Task::Earlier(finished - FINISHED_SHOWN));
        }
        list
    }

    /// The rows the list shows: the panel's, or with a search, every task it matches, best first.
    pub(super) fn tasks_found(&self) -> Vec<(Task, Vec<u32>)> {
        let Some(super::Modal::Tasks(tasks)) = &self.modal else {
            return Vec::new();
        };
        if tasks.search.query.is_empty() {
            return self
                .panel_list(tasks.earlier)
                .into_iter()
                .map(|t| (t, Vec::new()))
                .collect();
        }
        let all = self.task_list();
        let texts: Vec<String> = all.iter().map(|t| self.task_text(t)).collect();
        let mut found: Vec<(Task, Vec<u32>)> = super::palette::search(&tasks.search.query, &texts)
            .into_iter()
            .map(|(i, hits)| (all[i].clone(), hits))
            .collect();
        // Running first, then finished, best first within each.
        found.sort_by_key(|(task, _)| self.task_finished(task));
        found
    }

    /// What the search matches a task by: its name, then its kind.
    fn task_text(&self, task: &Task) -> String {
        match task {
            Task::Command(p) => format!(
                "{}\tcommand {}",
                p.command.lines().next().unwrap_or_default(),
                p.id
            ),
            Task::Subagent(i) => {
                let child = &self.children[*i];
                format!("{}\t{}", child.label, child.agent)
            }
            Task::Earlier(_) => String::new(),
        }
    }

    /// The tasks still running, for the footer.
    pub(super) fn running_tasks(&self) -> usize {
        self.background.len()
            + self
                .children
                .iter()
                .filter(|c| c.finished.is_none())
                .count()
    }

    /// Opens the list; empty, it says so.
    pub(super) fn open_tasks(&mut self) {
        self.modal = Some(super::Modal::Tasks(Tasks::default()));
    }

    pub(super) fn tasks_key(&mut self, key: KeyEvent) -> Action {
        let list: Vec<Task> = self.tasks_found().into_iter().map(|(t, _)| t).collect();
        let Some(super::Modal::Tasks(tasks)) = &mut self.modal else {
            return Action::Nothing;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let ctrl_c = ctrl && key.code == KeyCode::Char('c');
        let stop = ctrl && key.code == KeyCode::Char('d');
        if let Some(id) = tasks.open {
            return match key.code {
                _ if ctrl_c => Action::Close,
                _ if stop => Action::Kill(id),
                KeyCode::Esc | KeyCode::Left | KeyCode::Backspace => {
                    tasks.open = None;
                    Action::Nothing
                }
                _ => Action::Nothing,
            };
        }
        tasks.search.selected = tasks.selected_in(&list);
        let query = tasks.search.query.clone();
        let action = match key.code {
            _ if stop => match list.get(tasks.search.selected) {
                Some(Task::Command(p)) if p.exit.is_none() => Action::Kill(p.id),
                _ => Action::Nothing,
            },
            KeyCode::Enter | KeyCode::Right => match list.get(tasks.search.selected) {
                Some(task) => Self::choose(tasks, task),
                None => Action::Nothing,
            },
            _ => match tasks.search.key(&key, list.len()) {
                super::palette::Nav::Close => Action::Close,
                _ => Action::Nothing,
            },
        };
        // The highlight stays on the task now selected; a new search starts from its top.
        tasks.pinned = match tasks.search.query == query {
            true => list.get(tasks.search.selected).map(Task::key),
            false => None,
        };
        action
    }

    fn choose(tasks: &mut Tasks, task: &Task) -> Action {
        match task {
            Task::Command(p) => {
                tasks.open = Some(p.id);
                Action::Nothing
            }
            Task::Subagent(i) => Action::Focus(*i),
            Task::Earlier(_) => {
                tasks.earlier = true;
                Action::Nothing
            }
        }
    }

    /// A click on row `row` of the panel: it opens, as Enter would.
    pub(super) fn tasks_click(&mut self, row: usize) -> Action {
        let list: Vec<Task> = self.tasks_found().into_iter().map(|(t, _)| t).collect();
        let Some(super::Modal::Tasks(tasks)) = &mut self.modal else {
            return Action::Nothing;
        };
        match list.get(row) {
            Some(task) => {
                tasks.search.selected = row;
                tasks.pinned = Some(task.key());
                Self::choose(tasks, task)
            }
            None => Action::Nothing,
        }
    }

    /// The panel's height: the list, or an opened command's output, which may take most of the screen.
    /// The task list, or the command opened from it, as the command bar shows it; each row's line, for clicks,
    /// goes to `task_rows` as an offset into these lines.
    pub(super) fn tasks_lines(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        self.task_rows.clear();
        let Some(super::Modal::Tasks(tasks)) = &self.modal else {
            return Vec::new();
        };
        let list = self.task_list();
        let mut rows: Vec<Line<'static>> = Vec::new();
        let open = tasks.open.and_then(|id| {
            list.iter().find_map(|task| match task {
                Task::Command(p) if p.id == id => Some(p.clone()),
                _ => None,
            })
        });
        match open {
            Some(p) => {
                let outside = if p.escalated {
                    " · outside the sandbox"
                } else {
                    ""
                };
                rows.push(Line::styled(
                    clip(
                        &format!(
                            "Command {} · {}{outside} · {}",
                            p.id,
                            command_state(&p),
                            p.command
                        ),
                        width,
                    ),
                    accent(),
                ));
                let output = tail(&p.output, height.saturating_sub(2));
                if output.is_empty() {
                    rows.push(Line::styled("  no output yet", dim()));
                }
                for line in output {
                    rows.push(Line::raw(clip(&format!("  {line}"), width)));
                }
                let stop = if p.exit.is_none() {
                    "Ctrl-D stop · "
                } else {
                    ""
                };
                rows.truncate(height.saturating_sub(1));
                rows.push(Line::styled(format!("{stop}Esc back"), dim()));
            }
            None if tasks.open.is_some() => {
                rows.push(Line::styled("That command is gone.", dim()));
                rows.push(Line::styled("Esc back", dim()));
            }
            None => {
                let (lines, placed) = self.tasks_list(width, height);
                for (line, row) in placed {
                    self.task_rows.push((
                        ratatui::layout::Rect::new(0, line as u16, width as u16, 1),
                        row,
                    ));
                }
                rows = lines;
            }
        }
        rows.truncate(height);
        rows
    }

    /// The list, in the palette, and which line each row is on.
    fn tasks_list(&self, width: usize, height: usize) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
        let found = self.tasks_found();
        let list: Vec<Task> = found.iter().map(|(t, _)| t.clone()).collect();
        let selected = self.tasks_open().map_or(0, |t| t.selected_in(&list));
        let query = self.tasks_open().map_or("", |t| t.search.query.as_str());
        let running = super::theme::ok();
        let rows: Vec<super::palette::Row> = found
            .iter()
            .map(|(task, hits)| {
                let group = Some(
                    if self.task_finished(task) {
                        "finished"
                    } else {
                        "running"
                    }
                    .to_owned(),
                );
                match task {
                    Task::Command(p) => {
                        let mark = match p.exit {
                            None => Span::styled("⠋", running),
                            Some(0) => Span::styled("✓", running),
                            Some(_) => Span::styled("✗", super::theme::error()),
                        };
                        super::palette::Row {
                            group,
                            mark: Some(mark),
                            name: p.command.lines().next().unwrap_or_default().to_owned(),
                            hits: hits.clone(),
                            rest: vec![
                                Span::styled(
                                    super::palette::field(&format!("command {}", p.id), 12),
                                    dim(),
                                ),
                                Span::raw(command_state(p)),
                            ],
                            facts: if p.escalated {
                                "outside the sandbox".into()
                            } else {
                                String::new()
                            },
                        }
                    }
                    Task::Subagent(i) => {
                        let child = &self.children[*i];
                        let mark = match child.finished {
                            None => Span::styled("⠋", running),
                            Some((_, Ended::Completed)) => Span::styled("✓", running),
                            Some((_, Ended::Aborted)) => Span::styled("○", dim()),
                            Some(_) => Span::styled("✗", super::theme::error()),
                        };
                        super::palette::Row {
                            group,
                            mark: Some(mark),
                            name: child.label.clone(),
                            hits: hits.clone(),
                            rest: vec![
                                Span::styled(super::palette::field(&child.agent, 12), agent()),
                                Span::raw(child.state()),
                            ],
                            facts: if child.finished.is_none() {
                                child.doing.clone()
                            } else {
                                String::new()
                            },
                        }
                    }
                    Task::Earlier(n) => super::palette::Row {
                        group,
                        name: format!("⋯ {n} earlier"),
                        rest: vec![Span::styled("Enter shows them", dim())],
                        ..super::palette::Row::default()
                    },
                }
            })
            .collect();
        let live = self.running_tasks();
        let done = self.task_list().len() - live.min(self.task_list().len());
        super::palette::List {
            scope: "tasks",
            query,
            searches: true,
            reach: format!("{live} running · {done} finished"),
            header: None,
            rows: &rows,
            selected: selected.min(rows.len().saturating_sub(1)),
            name_width: (width / 3).clamp(16, 60),
            detail: vec![],
            keys: &[
                ("↑↓", "move"),
                ("Enter", "open"),
                ("Ctrl-D", "stop"),
                ("Esc", "close"),
            ],
            empty: if query.is_empty() {
                "No background commands or subagents".into()
            } else {
                format!("No task matches \"{query}\"")
            },
        }
        .layout(width, height)
    }

    /// Shows session `target` (`None` for this one, else one of its subagents) in place of the one shown. A
    /// subagent's conversation is drawn afresh from its session, then followed live. This session's view and its
    /// transcript are set aside as they are, beside the subagent on a wide screen, and keep its events meanwhile:
    /// they are never rebuilt from the session's records, which hold a tool batch's results only once every call
    /// in it is done, so a subagent that finished while others still run would drop out of the transcript.
    pub(super) async fn focus(&mut self, target: Option<usize>) {
        self.strip = None;
        if target == self.viewing() {
            return;
        }
        let Some(i) = target else {
            self.unstash_session();
            return;
        };
        let Some(ready) = &self.ready else { return };
        let session = ready
            .runtime
            .session(&ready.agent, self.children[i].id.clone());
        // Not `history`, which would wait for the turn that is running.
        let history = match session.history_so_far().await {
            Ok(history) => history,
            Err(error) => {
                self.view.notice(
                    Level::Error,
                    format!("could not read that conversation: {error}"),
                );
                return;
            }
        };
        let entries = session.entries().await;
        let child = &self.children[i];
        let mut view = View::new();
        view.verbosity = self.main_view_ref().verbosity;
        view.clear();
        view.notice(
            Level::Info,
            format!("{} subagent · {}", child.agent, child.label),
        );
        super::restore_view(&mut view, ready, &child.id, entries, &history).await;
        if child.finished.is_none() {
            view.follow(&history);
        }
        let shown = std::mem::replace(&mut self.view, view);
        match &mut self.focused {
            // Another subagent was shown: its view goes, and its transcript with it.
            Some(focused) => {
                focused.child = i;
                self.transcript = super::screen::Transcript::default();
            }
            // The session, as it is: its view, and its transcript to show beside the subagent.
            None => {
                self.focused = Some(super::Focused {
                    child: i,
                    session: shown,
                    transcript: std::mem::take(&mut self.transcript),
                })
            }
        }
    }

    /// This session in place of a subagent shown: its view and transcript as they were set aside, with what
    /// happened meanwhile.
    pub(super) fn unstash_session(&mut self) {
        if let Some(focused) = self.focused.take() {
            self.view = focused.session;
            self.transcript = focused.transcript;
        }
    }

    /// The sessions ← → step through and the agents strip lists: this one, then its subagents as
    /// [`subagent_order`](Self::subagent_order) has them, taken afresh so a subagent finishing moves it.
    /// Only running subagents are in it, and the one shown: a finished one leaves when you do, and stays in the
    /// task list.
    pub(super) fn agents(&self) -> Vec<Option<usize>> {
        std::iter::once(None)
            .chain(
                self.subagent_order()
                    .into_iter()
                    .filter(|&i| self.children[i].finished.is_none() || self.viewing() == Some(i))
                    .map(Some),
            )
            .collect()
    }

    /// Where the session shown is in `order`, as [`agents`](Self::agents) gives it.
    pub(super) fn shown_in(&self, order: &[Option<usize>]) -> usize {
        order.iter().position(|&o| o == self.viewing()).unwrap_or(0)
    }

    /// Whether there are subagents to step through: one running, or one shown.
    pub(super) fn has_agents(&self) -> bool {
        self.agents().len() > 1
    }

    /// Shows the session after (`step` 1) or before (-1) the one shown, in [`agents`](Self::agents) order.
    pub(super) async fn cycle(&mut self, step: isize) {
        if !self.has_agents() {
            return;
        }
        let order = self.agents();
        let at = self.shown_in(&order) as isize;
        let next = (at + step).rem_euclid(order.len() as isize);
        self.focus(order[next as usize]).await;
    }

    /// How many rows the agents strip takes: none without subagents.
    pub(super) fn strip_rows(&self) -> usize {
        match self.agents().len() {
            1 => 0,
            n => n.min(STRIP_ROWS),
        }
    }

    /// The agents strip's rows: this session and its subagents, at most [`STRIP_ROWS`], the shown one and the
    /// selected one among them; with what each is doing.
    pub(super) fn strip_lines(&self, width: usize) -> Vec<Line<'static>> {
        let order = self.agents();
        let selected = self.strip;
        let shown = self.shown_in(&order);
        // Keep the selected row, else the one shown, in view.
        let keep = selected.unwrap_or(shown);
        let first = super::palette::first_shown(keep, STRIP_ROWS);
        let mut rows = Vec::new();
        for (i, target) in order.iter().enumerate().skip(first).take(STRIP_ROWS) {
            let viewing = i == shown;
            let (mark, name, words) = match target {
                None => {
                    let busy = self.main_view_ref().is_busy();
                    let words = if busy {
                        "this session · working"
                    } else {
                        "this session"
                    };
                    (
                        Span::styled("●", accent()),
                        "main".to_owned(),
                        words.to_owned(),
                    )
                }
                Some(c) => {
                    let child = &self.children[*c];
                    let mark = match child.finished {
                        None => Span::styled("⠋", super::theme::ok()),
                        Some((_, Ended::Completed)) => Span::styled("✓", super::theme::ok()),
                        Some((_, Ended::Aborted)) => Span::styled("○", dim()),
                        Some(_) => Span::styled("✗", super::theme::error()),
                    };
                    let words = match (&child.finished, child.doing.is_empty()) {
                        (None, false) => format!("{} · {}", child.state(), child.doing),
                        _ => format!(
                            "{} · {}",
                            child.state(),
                            child.label.lines().next().unwrap_or_default()
                        ),
                    };
                    (mark, child.agent.clone(), words)
                }
            };
            // A subagent shown says so; main, the usual, does not.
            let words = match (viewing, target) {
                (true, Some(_)) => format!("viewing · {words}"),
                _ => words,
            };
            let row = super::palette::Row {
                mark: Some(mark),
                name,
                rest: vec![Span::styled(words, dim())],
                ..super::palette::Row::default()
            };
            let picked = match selected {
                Some(at) => at == i,
                None => viewing && target.is_some(),
            };
            rows.push(super::palette::line(&row, picked, 12, width));
        }
        let hidden = order.len().saturating_sub(first + rows.len());
        if hidden > 0
            && let Some(last) = rows.last_mut()
        {
            *last = Line::styled(format!("    ⋯ {hidden} more · ↓ to see them"), dim());
        }
        rows
    }
}

/// The most rows the agents strip takes.
pub(super) const STRIP_ROWS: usize = 4;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_highlight_stays_on_its_task_when_the_list_reorders() {
        let mut tasks = Tasks::default();
        let before = [Task::Subagent(0), Task::Subagent(1), Task::Subagent(2)];
        tasks.search.selected = 1;
        tasks.pinned = Some(before[1].key());
        let after = [Task::Subagent(1), Task::Subagent(0), Task::Subagent(2)];
        assert_eq!(tasks.selected_in(&after), 0);
        assert_eq!(tasks.selected_in(&after[1..]), 1, "gone: the row it was on");
    }

    #[test]
    fn durations_read_one_way() {
        assert_eq!(duration(12), "12s");
        assert_eq!(duration(125), "2m 5s");
        assert_eq!(duration(7300), "2h 1m");
    }

    #[test]
    fn the_tail_is_the_last_lines_as_the_terminal_left_them() {
        let dir = std::env::temp_dir().join(format!("rho-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out");
        std::fs::write(
            &path,
            "one\ntwo\n\x1b[32mgreen\x1b[0m\nloading 10%\rloading 100%\n\n",
        )
        .unwrap();
        assert_eq!(tail(&path, 2), ["green", "loading 100%"]);
        assert_eq!(tail(&path, 10).len(), 4);
        assert!(tail(&dir.join("missing"), 3).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
