//! Manages the active session, saved sessions, and their titles.

use manifatura::{Session, SessionId};

use super::{App, PendingMessage, StartupReadiness, palette, view::Level};
use crate::agent::{fit_effort, new_session_id, recent_sessions, recorded_choice};
use crate::provider::qualified;

/// The `/sessions` picker: the row selected among those its search finds.
#[derive(Default)]
pub(super) struct SessionPicker {
    pub(super) search: palette::Search,
}

impl App {
    pub(super) fn open_rename(&mut self) {
        let Some(ready) = &self.ready else { return };
        let mut input = ratatui_textarea::TextArea::default();
        input.set_cursor_line_style(Default::default());
        input.set_placeholder_style(super::dim());
        input.set_placeholder_text("Session title");
        if let Some(label) = &ready.session().status().label {
            input.insert_str(label.replace(char::is_control, " "));
        }
        self.modal = Some(super::Modal::Rename(Box::new(input)));
    }

    pub(super) async fn save_rename(&mut self) {
        // A background command can wake the session while the editor is open.
        if self.main_view_ref().is_busy() || self.abort.is_some() {
            self.toast("Retry /rename when idle");
            return;
        }
        let (Some(ready), Some(super::Modal::Rename(input))) = (&self.ready, &self.modal) else {
            return;
        };
        let title = input.lines()[0].trim();
        if title.is_empty() {
            self.toast("Enter a session title");
            return;
        }
        let session = ready.session();
        if session.status().label.as_deref() == Some(title) {
            self.modal = None;
            return;
        }
        if let Err(problem) = session.set_label(title).await {
            self.view
                .notice(Level::Error, format!("could not rename session: {problem}"));
            return;
        }
        // Ignore a title still being generated from the first message.
        self.named.remove(session.id());
        if let Some(saved) = self.sessions.iter_mut().find(|s| &s.id == session.id()) {
            saved.label = Some(title.to_owned());
        }
        self.toast(format!("Renamed to {title}"));
        self.modal = None;
    }

    /// The sessions the picker's search matches, best first: each one's index and where its title matched.
    pub(super) fn resume_found(&self) -> Vec<(usize, Vec<u32>)> {
        let query = self
            .session_pick()
            .map_or("", |pick| pick.search.query.as_str());
        self.resume_found_for(query)
    }

    /// The sessions `query` matches, best first: each one's index and where its title matched.
    pub(super) fn resume_found_for(&self, query: &str) -> Vec<(usize, Vec<u32>)> {
        let texts: Vec<String> = self
            .sessions
            .iter()
            .map(|s| format!("{}\t{}", s.label.as_deref().unwrap_or(s.id.as_str()), s.id))
            .collect();
        palette::search(query, &texts)
    }

    /// Why session `id` cannot be deleted right now, if anything stops it.
    pub(super) fn delete_blocker(&self, id: &SessionId) -> Option<String> {
        let ready = self.ready.as_ref()?;
        let current = &ready.id == id;
        // A background command can wake the current session while the confirmation is open.
        if current
            && (self.main_view_ref().is_busy()
                || self.abort.is_some()
                || self.children.iter().any(|child| child.finished.is_none()))
        {
            return Some("Wait for agents before deleting this session".into());
        }
        None
    }

    /// Deletes session `id` and its subagents. If it was current, starts a new session.
    pub(super) async fn delete_session(&mut self, id: &SessionId) {
        use manifatura::Store;
        let Some(at) = self.sessions.iter().position(|session| &session.id == id) else {
            return;
        };
        let Some(session) = self.sessions.get(at) else {
            return;
        };
        let id = session.id.clone();
        let current = self.ready.as_ref().is_some_and(|ready| ready.id == id);
        if let Some(reason) = self.delete_blocker(&id) {
            self.toast(reason);
            return;
        }
        let name = session
            .label
            .clone()
            .unwrap_or_else(|| id.as_str().to_owned());
        let Some(ready) = &self.ready else { return };
        // A subagent's session is named after its parent's: `<parent>.<agent>-<id>`.
        let prefix = format!("{}.", id.as_str());
        let deleted: Result<(), manifatura::StoreError> = async {
            for child in ready.store.list().await? {
                if child.id.as_str().starts_with(&prefix) {
                    ready.store.delete(&child.id).await?;
                    let _ = ready.journal.clear_session(&child.id).await;
                    ready.exec.kill_all(&child.id);
                }
            }
            ready.store.delete(&id).await?;
            let _ = ready.journal.clear_session(&id).await;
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
        if matches!(&self.pending_message, Some(PendingMessage::ForSession { id: target, .. }) if target == &id)
        {
            self.restore_pending();
        }
        if let Some(at) = self.sessions.iter().position(|session| session.id == id) {
            self.sessions.remove(at);
        }
        if current {
            self.modal = None;
            self.new_session();
        }
        self.toast(format!("Deleted {name} and its subagents"));
        let left = self.resume_found().len();
        if self.sessions.is_empty() {
            if self.session_pick().is_some() {
                self.modal = None;
            }
        } else if let Some(pick) = self.session_pick_mut() {
            pick.search.selected = pick.search.selected.min(left.saturating_sub(1));
        }
    }

    /// Names a session that has no name yet after `request`, in the background: the plan's small model writes a
    /// title, kept as the session's label for `/sessions`. Once a session, whether or not it works.
    pub(super) fn name_session(&mut self, request: &str) {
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
        let models = ready.models.clone();
        let model = self.model.clone();
        let effort = self.effort;
        let request = request.to_owned();
        let titles = self.titles.0.clone();
        tokio::spawn(async move {
            match crate::agent::suggest_title(&session, &models, &model, effort, &request).await {
                Ok(title) => {
                    let _ = titles.send((session, title));
                }
                Err(problem) => {
                    tracing::debug!("could not name session {}: {problem}", session.id())
                }
            }
        });
    }

    pub(super) async fn apply_title(&mut self, session: Session, title: String) {
        if !self.named.contains(session.id()) {
            return;
        }
        if let Err(problem) = session.set_label(title.clone()).await {
            tracing::debug!("could not name session {}: {problem}", session.id());
        } else if self.session_pick().is_none()
            && let Some(saved) = self.sessions.iter_mut().find(|s| &s.id == session.id())
        {
            saved.label = Some(title);
        }
    }

    pub(super) fn new_session(&mut self) {
        // A new session starts from your `system.md` as it is now.
        if let Some(ready) = self.ready.as_mut() {
            let (problem, changed) = ready.refresh_base(&crate::paths::config_dir());
            let changed = changed.map(|base| match &base.file {
                Some(path) => format!("instructions from {}", path.display()),
                None => "rho's own instructions".to_owned(),
            });
            if let Some(problem) = problem {
                self.view.notice(Level::Warn, problem);
            }
            if let Some(changed) = changed {
                self.toast(changed);
            }
        }
        let Some(ready) = &self.ready else { return };
        let id = new_session_id();
        // It starts on the last model and effort chosen, which its first turn records.
        self.model = self
            .start_with
            .0
            .as_deref()
            .map(qualified)
            .unwrap_or_default();
        self.effort = fit_effort(&ready.models, &self.model, self.start_with.1);
        self.forget_children();
        self.view.clear();
        self.switch(id);
    }

    pub(super) async fn resume(&mut self, id: SessionId) {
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

    /// Starts an independent session just before `point`, and leaves its message in the composer to edit.
    pub(super) async fn fork_from(&mut self, point: super::messages::MessagePoint) -> bool {
        if self.view.is_busy() || self.rewinding.is_some() {
            self.modal = None;
            self.toast("Retry /fork when idle");
            return false;
        }
        let Some(source) = self.ready.as_ref().map(|ready| ready.session()) else {
            return false;
        };
        let id = new_session_id();
        if let Err(error) = source.fork(point.id.clone(), id.clone()).await {
            self.modal = None;
            self.view
                .notice(Level::Error, format!("could not fork the session: {error}"));
            return false;
        }
        let entries = source.entries().await.unwrap_or_default();
        self.modal = None;
        if !self.show_session_opening(id, false).await {
            return false;
        }
        self.input = super::composer();
        let text = self.pasted.recall(&entries, &point.id, &point.text);
        self.input.insert_str(text);
        self.toast("Forked session");
        true
    }

    pub(super) async fn show_session(&mut self, id: SessionId) -> bool {
        self.show_session_opening(id, true).await
    }

    /// Opens session `id`. A fork skips the rewind undo row: its copied records did not rewind its files.
    async fn show_session_opening(&mut self, id: SessionId, recall_rewind: bool) -> bool {
        let Some(ready) = &self.ready else {
            return false;
        };
        if self.startup_readiness() == StartupReadiness::WaitingForMcp {
            use manifatura::Store;
            match ready.store.load(&id).await {
                Ok(entries) => {
                    let entries_for_undo = recall_rewind.then(|| entries.clone());
                    let (model, effort) = recorded_choice(&entries);
                    if let Some(model) = model {
                        self.model = qualified(&model);
                    }
                    self.effort = fit_effort(
                        &ready.models,
                        &self.model,
                        effort.map_or(self.effort, Option::from),
                    );
                    self.view.clear();
                    let history = manifatura::Entry::history(&entries);
                    super::restore_view(
                        &mut self.view,
                        ready,
                        &id,
                        Ok::<_, String>(entries),
                        &history,
                    )
                    .await;
                    self.switch(id);
                    if let Some(entries) = entries_for_undo {
                        self.recall_rewind(&entries).await;
                    }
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
                let entries = session.entries().await;
                let recalled = recall_rewind.then(|| entries.clone().unwrap_or_default());
                let Some(ready) = &self.ready else {
                    return false;
                };
                super::restore_view(&mut self.view, ready, &id, entries, &history).await;
                self.adopt_choice(&session);
                self.switch(id);
                if let Some(recalled) = recalled {
                    self.recall_rewind(&recalled).await;
                }
                if let Ok(snap) = session.inspect().await
                    && (!snap.unanswered_calls.is_empty()
                        || matches!(
                            snap.last_role,
                            Some(manifatura::Role::User | manifatura::Role::Tool)
                        ))
                {
                    self.view
                        .notice(Level::Warn, "Unfinished turn · /resume to continue");
                }
                true
            }
            Err(error) if matches!(&error, manifatura::Error::Store(e) if e.is_conflict()) => {
                self.view.notice(Level::Error, Self::session_error(&error));
                false
            }
            Err(error) => {
                self.view
                    .notice(Level::Error, format!("Could not resume session: {error}"));
                false
            }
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
            status.session_reasoning.map_or(self.effort, Option::from),
        );
    }

    fn switch(&mut self, id: SessionId) {
        self.events = None;
        self.undo = None;
        self.abort = None;
        self.background.clear();
        if let Some(ready) = &mut self.ready {
            ready.select(id);
        }
        self.read_context();
        self.subscribe_when_ready();
    }
}
