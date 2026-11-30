//! The `/mcp` list: every server in the config and where it stands. Enter does what the selected server needs:
//! lists a connected server's tools, signs in to one that asks, starts a failed or disabled one again. Space turns
//! a server off or on (saved in `config.toml`), `r` reconnects it, Esc closes.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme::{error, ok, warn};
use super::view::{accent, clip, dim};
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
    selected: usize,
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
    pub(crate) fn key(&mut self, key: KeyEvent, servers: &[Server]) -> Option<Outcome> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let selected = servers.get(self.selected.min(servers.len().saturating_sub(1)));
        match key.code {
            KeyCode::Esc => return Some(Outcome::Close),
            KeyCode::Char('c') if ctrl => return Some(Outcome::Close),
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(servers.len().saturating_sub(1));
            }
            KeyCode::Enter => return selected.and_then(enter).map(|(_, outcome)| outcome),
            KeyCode::Char(' ') => {
                let server = selected?;
                let off = !matches!(server.status, Status::Disabled);
                return Some(Outcome::Disable(server.name.clone(), off));
            }
            KeyCode::Char('r') => {
                let server = selected?;
                if !matches!(server.status, Status::Disabled | Status::Starting) {
                    return Some(Outcome::Reconnect(server.name.clone()));
                }
            }
            _ => {}
        }
        None
    }

    fn lines(&self, servers: &[Server], width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(width), usize::from(height));
        let connected = servers
            .iter()
            .filter(|s| matches!(s.status, Status::Connected(_)))
            .count();
        let mut rows = vec![Line::from(vec![
            Span::styled("MCP servers", accent()),
            Span::styled(
                format!(" · {connected} of {} connected", servers.len()),
                dim(),
            ),
        ])];
        if servers.is_empty() {
            rows.push(Line::styled(
                "  none yet: rho mcp add <name> --url <url>, or rho mcp add <name> -- <command>",
                dim(),
            ));
            rows.push(Line::styled("Esc close", dim()));
            return rows;
        }
        let selected = self.selected.min(servers.len() - 1);
        let name_width = servers
            .iter()
            .map(|s| s.name.chars().count())
            .max()
            .unwrap_or(0)
            .min(24);
        // The selected server's problem gets lines of its own below the list.
        let detail: Vec<String> = match &servers[selected].status {
            Status::Failed(problem) => problem.lines().skip(1).take(4).map(String::from).collect(),
            Status::NeedsSignIn => vec![format!(
                "Enter opens the sign-in in your browser; on another machine, paste the address it ends on in the \
                 composer, or run `rho mcp login {}`",
                servers[selected].name
            )],
            _ => Vec::new(),
        };
        let count = height.saturating_sub(2 + detail.len()).max(1);
        let first = (selected + 1).saturating_sub(count);
        for (at, server) in servers.iter().enumerate().skip(first).take(count) {
            let (mark, mark_style, words) = state(server);
            let chosen = at == selected;
            let pointer = if chosen { "› " } else { "  " };
            let name = format!("{:<name_width$}  ", clip(&server.name, name_width));
            let name_style = match (&server.status, chosen) {
                (Status::Disabled, _) => dim(),
                (_, true) => accent(),
                _ => Style::new().add_modifier(Modifier::BOLD),
            };
            let room = width.saturating_sub(2 + 2 + name.chars().count());
            let target = server.target();
            let words = clip(&words, room);
            let room = room.saturating_sub(words.chars().count() + 3);
            rows.push(Line::from(vec![
                Span::styled(pointer, accent()),
                Span::styled(format!("{mark} "), mark_style),
                Span::styled(name, name_style),
                Span::styled(words, mark_style),
                Span::styled(
                    if room > 8 {
                        format!(" · {}", clip(&target, room))
                    } else {
                        String::new()
                    },
                    dim(),
                ),
            ]));
        }
        for line in detail {
            rows.push(Line::styled(clip(&format!("    {line}"), width), dim()));
        }
        let server = &servers[selected];
        let mut hint = vec!["↑↓ select".to_owned()];
        if let Some((what, _)) = enter(server) {
            hint.push(format!("Enter {what}"));
        }
        hint.push(
            if matches!(server.status, Status::Disabled) {
                "Space turn on"
            } else {
                "Space turn off"
            }
            .to_owned(),
        );
        if !matches!(server.status, Status::Disabled | Status::Starting) {
            hint.push("r reconnect".into());
        }
        hint.push("Esc close · /mcp grants for workspace access".into());
        rows.push(Line::styled(hint.join(" · "), dim()));
        rows.truncate(height);
        rows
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
            picker.key(key(KeyCode::Char(' ')), &servers),
            Some(Outcome::Disable("broken".into(), true))
        );
        assert_eq!(
            picker.key(key(KeyCode::Char('r')), &servers),
            Some(Outcome::Reconnect("broken".into()))
        );
        assert_eq!(
            picker.key(key(KeyCode::Esc), &servers),
            Some(Outcome::Close)
        );
    }
}
