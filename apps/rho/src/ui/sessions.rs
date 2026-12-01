//! Starts and resumes sessions and replaces the active session's UI state.

use manifatura::{Session, SessionId};

use super::{App, view::Level};
use crate::agent::{fit_effort, recent_sessions, recorded_choice};
use crate::provider::qualified;

impl App {
    pub(super) fn new_session(&mut self) {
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

    pub(super) async fn show_session(&mut self, id: SessionId) -> bool {
        let Some(ready) = &self.ready else {
            return false;
        };
        if self.opening_workspace() {
            use manifatura::Store;
            match ready.store.load(&id).await {
                Ok(entries) => {
                    let (model, effort) = recorded_choice(&entries);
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
}
