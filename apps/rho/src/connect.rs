//! The same provider and method choices in `/connect` and `rho auth login`: the providers, then how to reach the one
//! chosen, a key or a server's URL when it needs one.

use crate::provider::{Access, Connections, DEFAULT_SERVER_URL, Kind};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

pub(crate) enum Dialog {
    /// The providers, the selected one by its place in [`Kind::ALL`].
    Providers(usize),
    /// How to reach `kind`: the selected one of [`ways`].
    Ways {
        kind: Kind,
        at: usize,
    },
    /// A key for `kind`, as typed.
    Key {
        kind: Kind,
        key: String,
    },
    /// An OpenAI-compatible server's URL, as typed.
    Url(String),
    VertexTarget(String),
    /// The key it takes, if any, as typed.
    ServerKey {
        url: String,
        key: String,
    },
}

/// A way to reach a provider, or to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Way {
    ChatGpt,
    Key,
    Environment,
    Adc,
    Server,
    Disconnect,
}

/// The ways to reach `kind`, in the order they are offered, with what each does; `Disconnect` when it is connected.
pub(crate) fn ways(kind: Kind, connected: bool) -> Vec<(Way, String, String)> {
    let mut ways = match kind {
        Kind::Server => vec![(
            Way::Server,
            "Server URL".to_owned(),
            "llama.cpp's llama-server, vLLM, or a hosted API that speaks Chat Completions"
                .to_owned(),
        )],
        _ => {
            let env = kind.env().unwrap_or_default();
            let mut ways = Vec::new();
            if kind == Kind::OpenAi {
                ways.push((
                    Way::ChatGpt,
                    "ChatGPT plan".to_owned(),
                    "sign in in your browser; uses your plan's limits".to_owned(),
                ));
            }
            ways.push((
                Way::Key,
                "API key".to_owned(),
                format!("paste a key from {}; rho keeps it", kind.keys_at()),
            ));
            ways.push((
                Way::Environment,
                env.to_owned(),
                "read the key from the environment".to_owned(),
            ));
            if kind == Kind::Vertex {
                ways.push((
                    Way::Adc,
                    "Application Default Credentials".into(),
                    "Google Cloud project and location".into(),
                ));
            }
            ways
        }
    };
    if connected {
        ways.push((
            Way::Disconnect,
            "Disconnect".to_owned(),
            format!("stop using {}", kind.title()),
        ));
    }
    ways
}

pub(crate) enum Action {
    Cancel,
    Connect(Kind, Access),
    /// An OpenAI-compatible server at `url`, with the key it takes, if any.
    Server {
        url: String,
        key: Option<String>,
    },
    Disconnect(Kind),
}

impl Dialog {
    pub fn new() -> Self {
        Self::Providers(0)
    }

    pub fn prompt(&self, now: &Connections) -> String {
        match self {
            Self::Providers(_) => {
                let list: Vec<String> = Kind::ALL
                    .iter()
                    .enumerate()
                    .map(|(i, kind)| {
                        let on = now
                            .get(*kind)
                            .map(|c| format!(" ({})", c.how()))
                            .unwrap_or_default();
                        format!("{}  {}{on}", i + 1, kind.title())
                    })
                    .collect();
                format!(
                    "Connect a provider · several can be at once\n{}\nEsc cancels",
                    list.join("\n")
                )
            }
            Self::Ways { kind, .. } => {
                let list: Vec<String> = ways(*kind, now.get(*kind).is_some())
                    .iter()
                    .enumerate()
                    .map(|(i, (_, name, about))| format!("{}  {name}: {about}", i + 1))
                    .collect();
                format!(
                    "{} · choose how\n{}\n← providers · Esc cancels",
                    kind.title(),
                    list.join("\n")
                )
            }
            Self::VertexTarget(target) => {
                format!("Google ADC · project/location, then Enter; Esc cancels\n{target}")
            }
            Self::Url(url) => {
                format!("OpenAI-compatible server · its URL, then Enter; Esc cancels\n{url}")
            }
            Self::ServerKey { url, key } => format!(
                "{url} · its API key, if it takes one; Enter without one connects as it is\n{}",
                "•".repeat(key.chars().count().min(40))
            ),
            Self::Key { kind, key } => format!(
                "{} API key from {} · Enter saves, Esc cancels\n{}",
                kind.title(),
                kind.keys_at(),
                "•".repeat(key.chars().count().min(40))
            ),
        }
    }

    pub fn input(&mut self, event: Event, now: &Connections) -> Option<Action> {
        if let Event::Paste(text) = event {
            match self {
                Self::Key { key, .. } | Self::ServerKey { key, .. } => key.push_str(text.trim()),
                Self::Url(url) | Self::VertexTarget(url) => url.push_str(text.trim()),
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
        let typing = !key.modifiers.contains(KeyModifiers::CONTROL);
        match self {
            Self::Providers(at) => {
                let picked = match key.code {
                    KeyCode::Char(c @ '1'..='9') => {
                        Some(c as usize - '1' as usize).filter(|i| *i < Kind::ALL.len())
                    }
                    KeyCode::Enter | KeyCode::Right => Some(*at),
                    KeyCode::Up => {
                        *at = at.saturating_sub(1);
                        None
                    }
                    KeyCode::Down => {
                        *at = (*at + 1).min(Kind::ALL.len() - 1);
                        None
                    }
                    _ => None,
                };
                if let Some(i) = picked {
                    let kind = Kind::ALL[i];
                    *self = match (kind, now.get(kind)) {
                        // An unconnected server has one way: its URL.
                        (Kind::Server, None) => Self::Url(DEFAULT_SERVER_URL.into()),
                        _ => Self::Ways { kind, at: 0 },
                    };
                }
                None
            }
            Self::Ways { kind, at } => {
                let kind = *kind;
                let offered = ways(kind, now.get(kind).is_some());
                let picked = match key.code {
                    KeyCode::Char(c @ '1'..='9') => {
                        Some(c as usize - '1' as usize).filter(|i| *i < offered.len())
                    }
                    KeyCode::Enter | KeyCode::Right => Some(*at),
                    KeyCode::Up => {
                        *at = at.saturating_sub(1);
                        None
                    }
                    KeyCode::Down => {
                        *at = (*at + 1).min(offered.len() - 1);
                        None
                    }
                    KeyCode::Left | KeyCode::Backspace => {
                        *self =
                            Self::Providers(Kind::ALL.iter().position(|k| *k == kind).unwrap_or(0));
                        None
                    }
                    _ => None,
                };
                match picked.map(|i| offered[i].0) {
                    Some(Way::Adc) => {
                        let (project, location) = crate::provider::vertex_target();
                        let target = if project.is_empty() {
                            String::new()
                        } else {
                            format!("{project}/{location}")
                        };
                        *self = Self::VertexTarget(target);
                    }
                    Some(Way::ChatGpt) => return Some(Action::Connect(kind, Access::ChatGpt)),
                    Some(Way::Environment) => {
                        return Some(Action::Connect(kind, Access::Environment));
                    }
                    Some(Way::Disconnect) => return Some(Action::Disconnect(kind)),
                    Some(Way::Key) => {
                        *self = Self::Key {
                            kind,
                            key: String::new(),
                        }
                    }
                    Some(Way::Server) => {
                        let url = match now.get(Kind::Server) {
                            Some(crate::provider::Connection::Server(s)) => s.url.clone(),
                            _ => DEFAULT_SERVER_URL.into(),
                        };
                        *self = Self::Url(url);
                    }
                    None => {}
                }
                None
            }
            Self::VertexTarget(target) => {
                match key.code {
                    KeyCode::Char(c) if typing => target.push(c),
                    KeyCode::Backspace if target.pop().is_some() => {}
                    KeyCode::Backspace | KeyCode::Left => {
                        *self = Self::Ways {
                            kind: Kind::Vertex,
                            at: 2,
                        }
                    }
                    KeyCode::Enter => {
                        let (project, location) = target
                            .trim()
                            .split_once('/')
                            .unwrap_or((target.trim(), "global"));
                        return Some(Action::Connect(
                            Kind::Vertex,
                            Access::Adc {
                                project: project.into(),
                                location: if location.is_empty() {
                                    "global"
                                } else {
                                    location
                                }
                                .into(),
                            },
                        ));
                    }
                    _ => {}
                }
                None
            }
            Self::Key { kind, key: secret } => {
                let kind = *kind;
                match key.code {
                    KeyCode::Char(c) if typing => secret.push(c),
                    KeyCode::Enter if !secret.trim().is_empty() => {
                        return Some(Action::Connect(
                            kind,
                            Access::Key {
                                key: std::mem::take(secret),
                            },
                        ));
                    }
                    // Backspace on an empty key, or ←, goes back to the ways.
                    KeyCode::Backspace if secret.pop().is_some() => {}
                    KeyCode::Backspace | KeyCode::Left => {
                        let at = ways(kind, now.get(kind).is_some())
                            .iter()
                            .position(|(w, ..)| *w == Way::Key)
                            .unwrap_or(0);
                        *self = Self::Ways { kind, at };
                    }
                    _ => {}
                }
                None
            }
            Self::Url(url) => {
                match key.code {
                    KeyCode::Char(c) if typing => url.push(c),
                    KeyCode::Backspace if url.pop().is_some() => {}
                    // Backspace on an empty URL, or ←, goes back to the providers.
                    KeyCode::Backspace | KeyCode::Left => *self = Self::Providers(3),
                    KeyCode::Enter if !url.trim().is_empty() => {
                        let url = std::mem::take(url);
                        *self = Self::ServerKey {
                            url,
                            key: String::new(),
                        };
                    }
                    _ => {}
                }
                None
            }
            Self::ServerKey { url, key: secret } => match key.code {
                KeyCode::Char(c) if typing => {
                    secret.push(c);
                    None
                }
                KeyCode::Enter => Some(Action::Server {
                    url: std::mem::take(url),
                    key: (!secret.is_empty()).then(|| std::mem::take(secret)),
                }),
                KeyCode::Backspace if secret.pop().is_some() => None,
                KeyCode::Backspace | KeyCode::Left => {
                    *self = Self::Url(std::mem::take(url));
                    None
                }
                _ => None,
            },
        }
    }
}

/// `rho auth login`: the same choices, in the terminal.
pub(crate) fn terminal(now: &Connections) -> anyhow::Result<Action> {
    use crossterm::{cursor::MoveTo, event, execute, style::Print, terminal::*};
    use std::io::{IsTerminal, stdout};
    anyhow::ensure!(
        std::io::stdin().is_terminal() && stdout().is_terminal(),
        "rho auth login needs a terminal; alternatively set OPENAI_API_KEY, ANTHROPIC_API_KEY, OPENROUTER_API_KEY, GEMINI_API_KEY or GOOGLE_CLOUD_API_KEY"
    );
    enable_raw_mode()?;
    let mut out = stdout();
    let result = (|| {
        execute!(out, EnterAlternateScreen, event::EnableBracketedPaste)?;
        let mut dialog = Dialog::new();
        loop {
            execute!(
                out,
                MoveTo(0, 0),
                Clear(ClearType::All),
                Print(dialog.prompt(now).replace('\n', "\r\n"))
            )?;
            if let Some(action) = dialog.input(event::read()?, now) {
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

    fn key(dialog: &mut Dialog, now: &Connections, code: KeyCode) -> Option<Action> {
        dialog.input(Event::Key(KeyEvent::from(code)), now)
    }

    #[test]
    fn studio_accepts_a_masked_key() {
        let now = Connections::default();
        let mut dialog = Dialog::new();
        key(&mut dialog, &now, KeyCode::Char('6'));
        key(&mut dialog, &now, KeyCode::Char('1'));
        dialog.input(Event::Paste("secret".into()), &now);
        assert!(!dialog.prompt(&now).contains("secret"));
        assert!(
            matches!(key(&mut dialog,&now,KeyCode::Enter),Some(Action::Connect(Kind::Gemini,Access::Key{key})) if key=="secret")
        );
    }

    #[test]
    fn vertex_accepts_a_masked_key_or_an_adc_target() {
        let now = Connections::default();
        let mut dialog = Dialog::new();
        key(&mut dialog, &now, KeyCode::Char('5'));
        key(&mut dialog, &now, KeyCode::Char('1'));
        dialog.input(Event::Paste("secret".into()), &now);
        assert!(!dialog.prompt(&now).contains("secret"));
        assert!(
            matches!(key(&mut dialog,&now,KeyCode::Enter),Some(Action::Connect(Kind::Vertex,Access::Key{key})) if key=="secret")
        );
        let mut dialog = Dialog::VertexTarget("my-project/europe-west4".into());
        assert!(
            matches!(key(&mut dialog,&now,KeyCode::Enter),Some(Action::Connect(Kind::Vertex,Access::Adc{project,location})) if project=="my-project" && location=="europe-west4")
        );
    }

    #[test]
    fn a_server_takes_a_url_then_a_key_it_may_not_need() {
        let now = Connections::default();
        let mut dialog = Dialog::new();
        key(&mut dialog, &now, KeyCode::Char('4'));
        assert!(matches!(&dialog, Dialog::Url(url) if url == DEFAULT_SERVER_URL));
        // Edited down to another port.
        for _ in 0..7 {
            key(&mut dialog, &now, KeyCode::Backspace);
        }
        dialog.input(Event::Paste("9090/v1".into()), &now);
        assert!(matches!(&dialog, Dialog::Url(url) if url == "http://localhost:9090/v1"));
        key(&mut dialog, &now, KeyCode::Enter);
        assert!(matches!(dialog, Dialog::ServerKey { .. }));
        // ← goes back with the URL as it was.
        key(&mut dialog, &now, KeyCode::Left);
        assert!(matches!(&dialog, Dialog::Url(url) if url == "http://localhost:9090/v1"));
        key(&mut dialog, &now, KeyCode::Enter);
        assert!(matches!(
            key(&mut dialog, &now, KeyCode::Enter),
            Some(Action::Server { url, key: None }) if url == "http://localhost:9090/v1"
        ));

        let mut dialog = Dialog::Url("https://api.example.com/v1".into());
        key(&mut dialog, &now, KeyCode::Enter);
        dialog.input(Event::Paste("sk-1".into()), &now);
        assert!(matches!(
            key(&mut dialog, &now, KeyCode::Enter),
            Some(Action::Server { key: Some(key), .. }) if key == "sk-1"
        ));
    }

    #[test]
    fn each_provider_has_its_ways_and_left_goes_back_a_step() {
        let now = Connections::default();
        let mut dialog = Dialog::new();
        key(&mut dialog, &now, KeyCode::Enter);
        assert!(matches!(
            dialog,
            Dialog::Ways {
                kind: Kind::OpenAi,
                at: 0
            }
        ));
        key(&mut dialog, &now, KeyCode::Down);
        key(&mut dialog, &now, KeyCode::Enter);
        assert!(matches!(
            dialog,
            Dialog::Key {
                kind: Kind::OpenAi,
                ..
            }
        ));
        // Backspace on an empty key, or ←, goes back to the ways.
        key(&mut dialog, &now, KeyCode::Backspace);
        assert!(matches!(
            dialog,
            Dialog::Ways {
                kind: Kind::OpenAi,
                at: 1
            }
        ));
        key(&mut dialog, &now, KeyCode::Left);
        assert!(matches!(dialog, Dialog::Providers(0)));

        // Anthropic: a key, or the environment's; no plan.
        key(&mut dialog, &now, KeyCode::Down);
        key(&mut dialog, &now, KeyCode::Enter);
        assert!(matches!(
            dialog,
            Dialog::Ways {
                kind: Kind::Anthropic,
                ..
            }
        ));
        assert!(matches!(
            key(&mut dialog, &now, KeyCode::Char('2')),
            Some(Action::Connect(Kind::Anthropic, Access::Environment))
        ));
        let mut dialog = Dialog::Ways {
            kind: Kind::OpenRouter,
            at: 0,
        };
        key(&mut dialog, &now, KeyCode::Enter);
        dialog.input(Event::Paste("sk-or-1".into()), &now);
        assert!(matches!(
            key(&mut dialog, &now, KeyCode::Enter),
            Some(Action::Connect(Kind::OpenRouter, Access::Key { key })) if key == "sk-or-1"
        ));
        assert_eq!(ways(Kind::OpenAi, false).len(), 3);
        assert_eq!(ways(Kind::OpenAi, true).last().unwrap().0, Way::Disconnect);
    }
}
