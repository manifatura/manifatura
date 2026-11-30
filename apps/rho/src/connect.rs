//! The same provider and method choices in `/connect` and `rho auth login`.

use crate::provider::{Connection, Method};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

pub(crate) enum Dialog {
    Providers,
    OpenAi,
    Key(String),
}

pub(crate) enum Action {
    Cancel,
    Choose(Method, Option<String>),
}

impl Dialog {
    pub fn prompt(&self, current: &Connection) -> String {
        match self {
            Self::Providers => format!("Connect a provider · {}\n1  OpenAI   ·   Esc cancels", current.label()),
            Self::OpenAi => "OpenAI · choose a connection\n1  Enter API key   2  ChatGPT plan   3  Use OPENAI_API_KEY   ·   Esc cancels".into(),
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
        match (self, key.code) {
            (stage @ Self::Providers, KeyCode::Char('1') | KeyCode::Enter) => *stage = Self::OpenAi,
            (stage @ Self::OpenAi, KeyCode::Char('1')) => *stage = Self::Key(String::new()),
            (Self::OpenAi, KeyCode::Char('2')) => {
                return Some(Action::Choose(Method::ChatGpt, None));
            }
            (Self::OpenAi, KeyCode::Char('3')) => {
                return Some(Action::Choose(Method::Environment, None));
            }
            (Self::Key(secret), KeyCode::Char(c))
                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                secret.push(c)
            }
            (Self::Key(secret), KeyCode::Backspace) => {
                secret.pop();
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
