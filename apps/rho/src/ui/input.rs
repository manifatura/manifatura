//! Keyboard, mouse, paste, modal, completion, and history-navigation handling for [`App`].

use crossterm::event::{
    Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use manifatura::SessionId;
use manifatura::actions::Answer;
use manifatura::skills::Skill;

use crate::connect::Action as ConnectAction;
use crate::provider::{Access, Connections, Kind};

use super::commands::{Completion, completions};
use super::confirm::{self, Confirm};
use super::rewind::{Outcome, Restore};
use super::screen::Transcript;
use super::view::Level;
use super::{
    App, Modal, clipboard, compose, composer, files, listing, messages, models, palette, skills,
};

impl App {
    pub(super) async fn input(&mut self, input: Input) {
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
                // An image comes as the path of its file, and stands in the message as `[Image #1]`.
                let text = match self.pasted.paste(&text) {
                    Some(Ok(marks)) => format!("{marks} "),
                    Some(Err(error)) => {
                        self.view.notice(Level::Warn, format!("{error:#}"));
                        text
                    }
                    None => text,
                };
                self.input
                    .insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
            }
            _ => {}
        }
        self.files.sync(&self.input, self.completions_hidden);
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
        if matches!(self.modal, Some(Modal::Fork(_))) {
            let Some(Modal::Fork(mut pick)) = self.modal.take() else {
                return;
            };
            match pick.key(key) {
                messages::Key::Cancel => {}
                messages::Key::Enter => {
                    if let Some(point) = pick.selected_point().cloned() {
                        self.fork_from(point).await;
                    } else {
                        self.modal = Some(Modal::Fork(pick));
                    }
                }
                messages::Key::Other => self.modal = Some(Modal::Fork(pick)),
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
            | Some(Modal::Fork(_))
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
            confirm::Key::Cancel => {
                if let confirm::Action::ResumeCall { token } = confirm.action {
                    self.answer_suspended_call(
                        &token,
                        manifatura::durable::WaitDecision::Deny {
                            reason: "skipped by user after interruption".into(),
                        },
                    )
                    .await;
                } else {
                    self.modal = confirm.back.take().map(|back| *back);
                }
            }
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
                confirm::Action::ResumeCall { token } => {
                    self.answer_suspended_call(&token, manifatura::durable::WaitDecision::Allow)
                        .await;
                }
            },
        }
    }

    pub(super) async fn key(&mut self, key: KeyEvent) {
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
    pub(super) fn completions(&self) -> Vec<Completion> {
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
    pub(super) fn browse(&mut self, step: isize) {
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
}
