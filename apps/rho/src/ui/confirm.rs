//! The confirmation modal before a destructive action: what will happen if it goes ahead, and the keys that
//! do it or stop it. Esc and n cancel, returning to whatever opened it; Enter and y confirm.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::SessionId;
use ratatui::text::{Line, Span};

use super::Modal;
use super::block::Block;
use super::palette;
use super::rewind::{Point, Restore};
use super::theme::{bright, dim, error, theme};
use super::view::clip;
use crate::provider::Kind;

/// What confirming does.
#[derive(Clone)]
pub(super) enum Action {
    DeleteSession(SessionId),
    Disconnect(Kind),
    Quit,
    Rewind { point: Point, restore: Restore },
    ResumeCall { token: String },
}

/// What a key did in the confirmation.
pub(super) enum Key {
    Confirm,
    Cancel,
    Ignore,
}

pub(super) struct Confirm {
    kind: &'static str,
    target: Vec<Span<'static>>,
    details: Vec<String>,
    verb: &'static str,
    problem: Option<String>,
    pub(super) action: Action,
    /// The modal Esc returns to, such as the picker the action came from.
    pub(super) back: Option<Box<Modal>>,
}

impl Confirm {
    pub(super) fn delete_session(
        id: SessionId,
        name: String,
        current: bool,
        back: Option<Box<Modal>>,
    ) -> Self {
        let mut details = Vec::new();
        if current {
            details.push("A new session will start.".to_owned());
        }
        details.push("Its background commands will stop too.".to_owned());
        Self {
            kind: "delete",
            target: vec![
                Span::styled(name, bright()),
                Span::styled("  and its subagents' sessions", dim()),
            ],
            details,
            verb: "Delete",
            problem: None,
            action: Action::DeleteSession(id),
            back,
        }
    }

    pub(super) fn disconnect(kind: Kind, back: Option<Box<Modal>>) -> Self {
        Self {
            kind: "disconnect",
            target: vec![Span::styled(kind.title().to_owned(), bright())],
            details: vec![
                "rho forgets this provider's saved connection. Other providers stay connected."
                    .to_owned(),
            ],
            verb: "Disconnect",
            problem: None,
            action: Action::Disconnect(kind),
            back,
        }
    }

    pub(super) fn quit(details: Vec<String>) -> Self {
        Self {
            kind: "quit",
            target: vec![Span::styled("rho".to_owned(), bright())],
            details,
            verb: "Quit",
            problem: None,
            action: Action::Quit,
            back: None,
        }
    }

    pub(super) fn rewind(point: Point, restore: Restore, back: Option<Box<Modal>>) -> Self {
        let first = point.text.lines().next().unwrap_or_default().to_owned();
        let detail = match restore {
            Restore::Both => {
                "The files go back to the snapshot before this message and the conversation branches before it."
            }
            Restore::Code => "The files go back to the snapshot before this message.",
            Restore::Conversation => "The conversation branches before this message.",
        };
        Self {
            kind: "rewind",
            target: vec![Span::styled(first, bright())],
            details: vec![
                detail.to_owned(),
                "Undo stays available under /rewind until you send another message.".to_owned(),
            ],
            verb: "Rewind",
            problem: None,
            action: Action::Rewind { point, restore },
            back,
        }
    }

    pub(super) fn resume_call(token: String, tool: String, kind: String) -> Self {
        let detail = if kind == "durable.interrupted" {
            "This tool was running when rho stopped. Confirm to run it again, or cancel to skip it."
        } else {
            "This tool paused waiting for confirmation. Confirm to allow it, or cancel to skip it."
        };
        Self {
            kind: "resume",
            target: vec![Span::styled(tool, bright())],
            details: vec![detail.to_owned()],
            verb: "Run",
            problem: None,
            action: Action::ResumeCall { token },
            back: None,
        }
    }

    /// Whether this confirmation is for the sessions picker, which should not move under it.
    pub(super) fn touches_sessions(&self) -> bool {
        matches!(self.action, Action::DeleteSession(_))
    }

    pub(super) fn set_problem(&mut self, problem: String) {
        self.problem = Some(problem);
    }

    pub(super) fn key(&self, key: KeyEvent) -> Key {
        if key.kind == KeyEventKind::Release {
            return Key::Ignore;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return match (key.modifiers.contains(KeyModifiers::CONTROL), key.code) {
                (true, KeyCode::Char('c')) => Key::Cancel,
                _ => Key::Ignore,
            };
        }
        match key.code {
            KeyCode::Enter | KeyCode::Char('y' | 'Y') => Key::Confirm,
            KeyCode::Esc | KeyCode::Char('n' | 'N') => Key::Cancel,
            _ => Key::Ignore,
        }
    }

    pub(super) fn lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let theme = theme();
        let inner = super::block::inner(width);
        let mut body: Vec<Line<'static>> = self
            .details
            .iter()
            .map(|detail| Line::styled(clip(detail, inner), dim()))
            .collect();
        if let Some(problem) = &self.problem {
            body.push(Line::styled(clip(problem, inner), error()));
        }
        let block = Block::new(self.kind, theme.error, self.target.clone())
            .fill(theme.waiting)
            .body(body);
        let mut out = block.lines(width);
        if height == 0 {
            return Vec::new();
        }
        let room = height.saturating_sub(1);
        out.truncate(room);
        out.extend(std::iter::repeat_n(
            Line::default(),
            room.saturating_sub(out.len()),
        ));
        out.push(palette::keys(
            &[("Enter/y", self.verb), ("n/Esc", "cancel")],
            width,
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent};
    use manifatura::SessionId;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    #[test]
    fn enter_or_y_confirms_esc_or_n_cancels_and_other_keys_do_nothing() {
        let confirm = Confirm::delete_session(SessionId::from("s"), "topic".into(), true, None);
        assert!(matches!(confirm.key(key(KeyCode::Enter)), Key::Confirm));
        assert!(matches!(confirm.key(key(KeyCode::Char('y'))), Key::Confirm));
        assert!(matches!(confirm.key(key(KeyCode::Char('Y'))), Key::Confirm));
        assert!(matches!(confirm.key(key(KeyCode::Esc)), Key::Cancel));
        assert!(matches!(confirm.key(key(KeyCode::Char('n'))), Key::Cancel));
        assert!(matches!(confirm.key(key(KeyCode::Char('x'))), Key::Ignore));
        assert!(matches!(confirm.key(key(KeyCode::Backspace)), Key::Ignore));
    }

    #[test]
    fn the_modal_shows_the_consequence_and_how_to_stop_it() {
        let confirm = Confirm::delete_session(
            SessionId::from("s"),
            "Fix the login redirect".into(),
            true,
            None,
        );
        let lines: Vec<String> = confirm
            .lines(80, 8)
            .into_iter()
            .map(|line| line.to_string())
            .collect();
        let text = lines.join("\n");
        assert!(text.contains("delete"), "{text}");
        assert!(text.contains("Fix the login redirect"), "{text}");
        assert!(text.contains("subagents' sessions"), "{text}");
        assert!(text.contains("A new session will start."), "{text}");
        assert!(text.contains("Enter/y Delete"), "{text}");
        assert!(text.contains("n/Esc cancel"), "{text}");
    }

    #[test]
    fn resume_call_modal_confirms_and_cancels() {
        let confirm = Confirm::resume_call(
            "tok-1".into(),
            "exec_command".into(),
            "durable.interrupted".into(),
        );
        assert!(matches!(confirm.key(key(KeyCode::Enter)), Key::Confirm));
        assert!(matches!(confirm.key(key(KeyCode::Esc)), Key::Cancel));
        let text: String = confirm
            .lines(80, 10)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("exec_command"), "{text}");
        assert!(text.contains("Enter/y Run"), "{text}");
    }
}
