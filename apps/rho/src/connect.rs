//! The same provider and method choices in `/connect` and `rho auth login`.

use crate::provider::{Connection, Method};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

pub(crate) enum Dialog {
    Providers,
    /// How to reach OpenAI, the selected one of [`METHODS`].
    OpenAi(usize),
    Key(String),
}

/// The ways to reach OpenAI, in the order they are offered: what each is, and what it does.
pub(crate) const METHODS: [(&str, &str); 3] = [
    (
        "ChatGPT plan",
        "sign in in your browser; uses your plan's limits",
    ),
    (
        "API key",
        "paste a key from platform.openai.com; rho keeps it",
    ),
    ("OPENAI_API_KEY", "read the key from the environment"),
];

pub(crate) enum Action {
    Cancel,
    Choose(Method, Option<String>),
}

impl Dialog {
    pub fn prompt(&self, current: &Connection) -> String {
        match self {
            Self::Providers => format!("Connect a provider · {}\n1  OpenAI   ·   Esc cancels", current.label()),
            Self::OpenAi(_) => "OpenAI · choose a connection\n1  ChatGPT plan   2  Enter API key   3  Use OPENAI_API_KEY   ·   Esc cancels".into(),
            Self::Key(key) => format!("OpenAI API key · Enter saves (blank reuses saved key), Esc cancels\n{}", "•".repeat(key.chars().count().min(40))),
        }
    }

    pub fn input(&mut self, event: Event) -> Option<Action> {
        if let Event::Paste(text) = event {
            if let Self::Key(key) = self {
                key.push_str(text.trim());
            }
            return None;
        }
        let Event::Key(key) = event else { return None };
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            return Some(Action::Cancel);
        }
        // A method by its number, or the one selected with Enter.
        let picked = match (&*self, key.code) {
            (Self::OpenAi(_), KeyCode::Char(c @ '1'..='3')) => Some(c as usize - '1' as usize),
            (Self::OpenAi(at), KeyCode::Enter) => Some(*at),
            _ => None,
        };
        if let Some(at) = picked {
            match at {
                0 => return Some(Action::Choose(Method::ChatGpt, None)),
                1 => *self = Self::Key(String::new()),
                _ => return Some(Action::Choose(Method::Environment, None)),
            }
            return None;
        }
        match (self, key.code) {
            (stage @ Self::Providers, KeyCode::Char('1') | KeyCode::Enter | KeyCode::Right) => {
                *stage = Self::OpenAi(0)
            }
            (Self::OpenAi(at), KeyCode::Up) => *at = at.saturating_sub(1),
            (Self::OpenAi(at), KeyCode::Down) => *at = (*at + 1).min(METHODS.len() - 1),
            (stage @ Self::OpenAi(_), KeyCode::Left | KeyCode::Backspace) => {
                *stage = Self::Providers
            }
            (stage @ Self::Key(_), KeyCode::Left) => *stage = Self::OpenAi(1),
            (Self::Key(secret), KeyCode::Char(c))
                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                secret.push(c)
            }
            // Backspace on an empty key goes back a step.
            (stage @ Self::Key(_), KeyCode::Backspace) => {
                if let Self::Key(secret) = stage
                    && secret.pop().is_none()
                {
                    *stage = Self::OpenAi(1);
                }
            }
            (Self::Key(secret), KeyCode::Enter) => {
                return Some(Action::Choose(
                    Method::SavedKey,
                    (!secret.is_empty()).then(|| std::mem::take(secret)),
                ));
            }
            _ => {}
        }
        None
    }
}

/// Keep terminal secret input separate from the normal command line and chat history.
pub(crate) fn terminal(current: &Connection) -> anyhow::Result<Action> {
    use crossterm::{cursor::MoveTo, event, execute, style::Print, terminal::*};
    use std::io::{IsTerminal, stdout};
    anyhow::ensure!(
        std::io::stdin().is_terminal() && stdout().is_terminal(),
        "rho auth login needs a terminal; alternatively set OPENAI_API_KEY"
    );
    enable_raw_mode()?;
    let mut out = stdout();
    let result = (|| {
        execute!(out, EnterAlternateScreen, event::EnableBracketedPaste)?;
        let mut dialog = Dialog::Providers;
        loop {
            execute!(
                out,
                MoveTo(0, 0),
                Clear(ClearType::All),
                Print(dialog.prompt(current).replace('\n', "\r\n"))
            )?;
            if let Some(action) = dialog.input(event::read()?) {
                return Ok(action);
            }
        }
    })();
    let _ = execute!(out, event::DisableBracketedPaste, LeaveAlternateScreen);
    disable_raw_mode()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn key(dialog: &mut Dialog, code: KeyCode) -> Option<Action> {
        dialog.input(Event::Key(KeyEvent::from(code)))
    }

    #[test]
    fn the_methods_are_rows_and_left_goes_back_a_step() {
        let mut dialog = Dialog::Providers;
        key(&mut dialog, KeyCode::Enter);
        assert!(matches!(dialog, Dialog::OpenAi(0)));
        key(&mut dialog, KeyCode::Down);
        key(&mut dialog, KeyCode::Enter);
        assert!(matches!(dialog, Dialog::Key(_)));
        // Backspace on an empty key, or ←, goes back to the methods.
        key(&mut dialog, KeyCode::Backspace);
        assert!(matches!(dialog, Dialog::OpenAi(1)));
        key(&mut dialog, KeyCode::Left);
        assert!(matches!(dialog, Dialog::Providers));
        key(&mut dialog, KeyCode::Enter);
        assert!(matches!(
            key(&mut dialog, KeyCode::Char('3')),
            Some(Action::Choose(Method::Environment, None))
        ));
    }
}
