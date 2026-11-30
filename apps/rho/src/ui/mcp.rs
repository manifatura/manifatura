//! The `/mcp` list, in the palette: every server in the config and where it stands. Typing searches. Enter does
//! what the selected server needs: lists a connected server's tools, signs in to one that asks, starts a failed or
//! disabled one again. ←→ turn a server off or on (saved in `config.toml`), Ctrl-R reconnects it, Esc clears the
//! search, then closes.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::palette;
use super::theme::{error, ok, warn};
use super::view::dim;
use crate::mcp::{Server, Status};

/// What a key asked for, by server name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Close,
    /// List its tools.
    Tools(String),
    SignIn(String),
    Reconnect(String),
    /// Turn it off (`true`) or on, and save that.
    Disable(String, bool),
}

#[derive(Default)]
pub(crate) struct McpPicker {
    /// The selected row, among the servers the search matches.
    selected: usize,
    query: String,
}

/// The mark and the words for where a server stands.
pub(crate) fn state(server: &Server) -> (&'static str, Style, String) {
    match &server.status {
        Status::Connected(started) => {
            let n = started.tools.len();
            let offered = if server.config.eager {
                "offered"
            } else {
                "found with find_tools"
            };
            (
                "✓",
                ok(),
                format!(
                    "connected · {n} tool{} · {offered}",
                    if n == 1 { "" } else { "s" }
                ),
            )
        }
        Status::NeedsSignIn => ("!", warn(), "asks you to sign in".into()),
        Status::Failed(problem) => (
            "✗",
            error(),
            format!("failed: {}", problem.lines().next().unwrap_or_default()),
        ),
        Status::Disabled => ("○", dim(), "disabled".into()),
        Status::Starting => ("…", dim(), "starting".into()),
    }
}

/// What Enter does for `server`, in the hint and in [`McpPicker::key`].
fn enter(server: &Server) -> Option<(&'static str, Outcome)> {
    let name = server.name.clone();
    match &server.status {
        Status::Connected(_) => Some(("tools", Outcome::Tools(name))),
        Status::NeedsSignIn => Some(("sign in", Outcome::SignIn(name))),
        Status::Failed(_) => Some(("retry", Outcome::Reconnect(name))),
        Status::Disabled => Some(("turn on", Outcome::Disable(name, false))),
        Status::Starting => None,
    }
}

impl McpPicker {
    /// The servers the search matches, best first, with where their names matched.
    fn found(&self, servers: &[Server]) -> Vec<(usize, Vec<u32>)> {
        let texts: Vec<String> = servers
            .iter()
            .map(|s| format!("{}\t{}", s.name, s.target()))
            .collect();
        palette::search(&self.query, &texts)
    }

    pub(crate) fn key(&mut self, key: KeyEvent, servers: &[Server]) -> Option<Outcome> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let found = self.found(servers);
        let selected = found
            .get(self.selected.min(found.len().saturating_sub(1)))
            .map(|(i, _)| &servers[*i]);
        match key.code {
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.selected = 0;
            }
            KeyCode::Esc => return Some(Outcome::Close),
            KeyCode::Char('c') if ctrl => return Some(Outcome::Close),
            KeyCode::Char('r') if ctrl => {
                let server = selected?;
                if !matches!(server.status, Status::Disabled | Status::Starting) {
                    return Some(Outcome::Reconnect(server.name.clone()));
                }
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(found.len().saturating_sub(1));
            }
            KeyCode::Enter => return selected.and_then(enter).map(|(_, outcome)| outcome),
            KeyCode::Left | KeyCode::Right => {
                let server = selected?;
                let off = !matches!(server.status, Status::Disabled);
                return Some(Outcome::Disable(server.name.clone(), off));
            }
            _ => {
                if palette::typed(&mut self.query, &key) {
                    self.selected = 0;
                }
            }
        }
        None
    }

    fn lines(&self, servers: &[Server], width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(width), usize::from(height));
        let connected = servers
            .iter()
            .filter(|s| matches!(s.status, Status::Connected(_)))
            .count();
        let found = self.found(servers);
        let selected = self.selected.min(found.len().saturating_sub(1));
        let name_width = servers
            .iter()
            .map(|s| s.name.chars().count())
            .max()
            .unwrap_or(0)
            .clamp(6, 24);
        let rows: Vec<palette::Row> = found
            .iter()
            .enumerate()
            .map(|(at, (i, hits))| {
                let server = &servers[*i];
                let (mark, mark_style, words) = state(server);
                let on = !matches!(server.status, Status::Disabled);
                let facts = match (at == selected, on) {
                    (true, true) => "‹ on ›",
                    (true, false) => "‹ off ›",
                    (false, true) => "on",
                    (false, false) => "off",
                };
                palette::Row {
                    mark: Some(Span::styled(mark, mark_style)),
                    name: server.name.clone(),
                    hits: hits.clone(),
                    rest: vec![
                        Span::styled(format!("{words}   "), mark_style),
                        Span::styled(server.target(), dim()),
                    ],
                    facts: facts.into(),
                    ..palette::Row::default()
                }
            })
            .collect();
        let chosen = found.get(selected).map(|(i, _)| &servers[*i]);
        // What the selected server needs, under the list.
        let detail = chosen.and_then(|server| match &server.status {
            Status::Failed(problem) => {
                let more: Vec<&str> = problem.lines().skip(1).take(1).collect();
                (!more.is_empty()).then(|| Line::styled(more.join(" "), error()))
            }
            Status::NeedsSignIn => Some(Line::styled(
                format!(
                    "Enter opens the sign-in in your browser; on another machine, paste the address it ends on in \
                     the composer, or run `rho mcp login {}`",
                    server.name
                ),
                dim(),
            )),
            _ => Some(Line::styled(
                "/mcp grants lists workspace approvals and read-only tools",
                dim(),
            )),
        });
        let enter_word = chosen.and_then(enter).map_or("", |(what, _)| what);
        let keys = [
            ("↑↓", "move"),
            ("←→", "on/off"),
            ("Enter", enter_word),
            ("Ctrl-R", "reconnect"),
            ("Esc", "close"),
        ];
        let keys: Vec<(&str, &str)> = keys.into_iter().filter(|(_, w)| !w.is_empty()).collect();
        palette::List {
            scope: "servers",
            query: &self.query,
            searches: true,
            reach: format!("{connected} of {} connected", servers.len()),
            header: None,
            rows: &rows,
            selected,
            name_width,
            detail,
            keys: &keys,
            empty: if servers.is_empty() {
                "none yet: rho mcp add <name> --url <url>, or rho mcp add <name> -- <command>"
                    .into()
            } else {
                format!("No server matches \"{}\"", self.query)
            },
        }
        .lines(width, height)
    }

    pub(super) fn height(&self, servers: &[Server], width: u16, limit: u16) -> u16 {
        self.lines(servers, width, limit).len() as u16
    }

    pub(super) fn draw(&self, servers: &[Server], f: &mut Frame, area: Rect) {
        let lines = self.lines(servers, area.width, area.height);
        let top = area.bottom() - lines.len() as u16;
        for (i, line) in lines.into_iter().enumerate() {
            f.render_widget(
                line,
                Rect {
                    y: top + i as u16,
                    height: 1,
                    ..area
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use manifatura::mcp::ServerConfig;

    use super::*;
    use crate::mcp::Started;

    fn server(name: &str, status: Status) -> Server {
        Server {
            name: name.into(),
            config: ServerConfig::http(format!("https://{name}.example/mcp")),
            disabled: matches!(status, Status::Disabled),
            status,
        }
    }

    fn servers() -> Vec<Server> {
        vec![
            server("exa", Status::Connected(Started { tools: Vec::new() })),
            server("linear", Status::NeedsSignIn),
            server(
                "broken",
                Status::Failed("mcp broken: initialize: refused\nsecond line".into()),
            ),
            server("old", Status::Disabled),
        ]
    }

    #[test]
    fn enter_does_what_each_server_needs_and_space_turns_it_off_or_on() {
        let servers = servers();
        let mut picker = McpPicker::default();
        let key = |code| KeyEvent::from(code);
        let rows: Vec<String> = picker
            .lines(&servers, 120, 12)
            .iter()
            .map(Line::to_string)
            .collect();
        assert!(rows[0].contains("1 of 4 connected"), "{rows:?}");
        assert!(
            rows[1].contains("✓ exa") && rows[1].contains("connected · 0 tools"),
            "{rows:?}"
        );
        assert!(
            rows[2].contains("! linear") && rows[2].contains("asks you to sign in"),
            "{rows:?}"
        );
        assert!(
            rows[3].contains("✗ broken") && rows[3].contains("failed: mcp broken"),
            "{rows:?}"
        );
        assert!(
            rows[4].contains("○ old") && rows[4].contains("disabled"),
            "{rows:?}"
        );
        assert!(rows.last().unwrap().contains("Enter tools"), "{rows:?}");
        // Typing searches; Esc clears it before it closes.
        picker.key(key(KeyCode::Char('l')), &servers);
        picker.key(key(KeyCode::Char('i')), &servers);
        assert_eq!(picker.found(&servers)[0].0, 1);
        assert_eq!(picker.key(key(KeyCode::Esc), &servers), None);

        let expected = [
            Some(Outcome::Tools("exa".into())),
            Some(Outcome::SignIn("linear".into())),
            Some(Outcome::Reconnect("broken".into())),
            Some(Outcome::Disable("old".into(), false)),
        ];
        for (at, want) in expected.into_iter().enumerate() {
            if at > 0 {
                picker.key(key(KeyCode::Down), &servers);
            }
            assert_eq!(picker.key(key(KeyCode::Enter), &servers), want);
        }
        // The failed server's problem shows under the list when it is selected.
        picker.key(key(KeyCode::Up), &servers);
        let rows: Vec<String> = picker
            .lines(&servers, 120, 12)
            .iter()
            .map(Line::to_string)
            .collect();
        assert!(rows.iter().any(|r| r.contains("second line")), "{rows:?}");
        assert_eq!(
            picker.key(key(KeyCode::Right), &servers),
            Some(Outcome::Disable("broken".into(), true))
        );
        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                &servers
            ),
            Some(Outcome::Reconnect("broken".into()))
        );
        assert_eq!(
            picker.key(key(KeyCode::Esc), &servers),
            Some(Outcome::Close)
        );
    }
}
