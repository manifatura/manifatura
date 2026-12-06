//! The same provider and method choices in `/connect` and `rho auth login`.

use crate::provider::{Connection, DEFAULT_SERVER_URL, Method};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

pub(crate) enum Dialog {
    Providers,
    /// How to reach OpenAI, the selected one of [`METHODS`].
    OpenAi(usize),
    Key(String),
    /// An OpenAI-compatible server's URL, as typed.
    Url(String),
    /// The key it takes, if any, as typed.
    ServerKey {
        url: String,
        key: String,
    },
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
    /// An OpenAI-compatible server at `url`, with the key it takes, if any.
    Server {
        url: String,
        key: Option<String>,
    },
}

impl Dialog {
    pub fn prompt(&self, current: &Connection) -> String {
        match self {
            Self::Providers => format!("Connect a provider · {}\n1  OpenAI   2  OpenAI-compatible server (llama.cpp, vLLM, …)   ·   Esc cancels", current.label()),
            Self::Url(url) => format!("OpenAI-compatible server · its URL, then Enter; Esc cancels\n{url}"),
            Self::ServerKey { url, key } => format!("{url} · its API key, if it takes one; Enter without one connects as it is\n{}", "•".repeat(key.chars().count().min(40))),
            Self::OpenAi(_) => "OpenAI · choose a connection\n1  ChatGPT plan   2  Enter API key   3  Use OPENAI_API_KEY   ·   Esc cancels".into(),
            Self::Key(key) => format!("OpenAI API key · Enter saves (blank reuses saved key), Esc cancels\n{}", "•".repeat(key.chars().count().min(40))),
        }
    }

    pub fn input(&mut self, event: Event) -> Option<Action> {
        if let Event::Paste(text) = event {
            match self {
                Self::Key(key) | Self::ServerKey { key, .. } => key.push_str(text.trim()),
                Self::Url(url) => url.push_str(text.trim()),
                _ => {}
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
            (stage @ Self::Providers, KeyCode::Char('2')) => {
                *stage = Self::Url(DEFAULT_SERVER_URL.into())
            }
            (Self::Url(url), KeyCode::Char(c))
                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                url.push(c)
            }
            // Backspace on an empty URL goes back a step.
            (stage @ Self::Url(_), KeyCode::Backspace) => {
                if let Self::Url(url) = stage
                    && url.pop().is_none()
                {
                    *stage = Self::Providers;
                }
            }
            (stage @ Self::Url(_), KeyCode::Left) => *stage = Self::Providers,
            (stage @ Self::Url(_), KeyCode::Enter) => {
                if let Self::Url(url) = stage
                    && !url.trim().is_empty()
                {
                    let url = std::mem::take(url);
                    *stage = Self::ServerKey {
                        url,
                        key: String::new(),
                    };
                }
            }
            (Self::ServerKey { key: secret, .. }, KeyCode::Char(c))
                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                secret.push(c)
            }
            (stage @ Self::ServerKey { .. }, KeyCode::Backspace | KeyCode::Left) => {
                if let Self::ServerKey { url, key: secret } = stage
                    && (key.code == KeyCode::Left || secret.pop().is_none())
                {
                    *stage = Self::Url(std::mem::take(url));
                }
            }
            (Self::ServerKey { url, key }, KeyCode::Enter) => {
                return Some(Action::Server {
                    url: std::mem::take(url),
                    key: (!key.is_empty()).then(|| std::mem::take(key)),
                });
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
    fn a_server_takes_a_url_then_a_key_it_may_not_need() {
        let mut dialog = Dialog::Providers;
        key(&mut dialog, KeyCode::Char('2'));
        assert!(matches!(&dialog, Dialog::Url(url) if url == DEFAULT_SERVER_URL));
        // Edited down to another port.
        for _ in 0..7 {
            key(&mut dialog, KeyCode::Backspace);
        }
        dialog.input(Event::Paste("9090/v1".into()));
        assert!(matches!(&dialog, Dialog::Url(url) if url == "http://localhost:9090/v1"));
        key(&mut dialog, KeyCode::Enter);
        assert!(matches!(dialog, Dialog::ServerKey { .. }));
        // ← goes back with the URL as it was.
        key(&mut dialog, KeyCode::Left);
        assert!(matches!(&dialog, Dialog::Url(url) if url == "http://localhost:9090/v1"));
        key(&mut dialog, KeyCode::Enter);
        assert!(matches!(
            key(&mut dialog, KeyCode::Enter),
            Some(Action::Server { url, key: None }) if url == "http://localhost:9090/v1"
        ));

        let mut dialog = Dialog::Url("https://api.example.com/v1".into());
        key(&mut dialog, KeyCode::Enter);
        dialog.input(Event::Paste("sk-1".into()));
        assert!(matches!(
            key(&mut dialog, KeyCode::Enter),
            Some(Action::Server { key: Some(key), .. }) if key == "sk-1"
        ));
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
