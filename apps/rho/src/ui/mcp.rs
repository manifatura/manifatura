//! The `/mcp` list, in the palette: every server in the config and where it stands. Typing searches. Enter does
//! what the selected server needs: lists a connected server's tools, signs in to one that asks, starts a failed or
//! disabled one again. ←→ turn a server off or on (saved in `config.toml`), Ctrl-R reconnects it, Esc clears the
//! search, then closes.

pub(super) mod lifecycle;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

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
fn status(server: &Server) -> (&'static str, Style, &'static str) {
    match server.status {
        Status::Connected(_) => ("✓", ok(), "connected"),
        Status::NeedsSignIn => ("!", warn(), "sign-in"),
        Status::Failed(_) => ("✗", error(), "failed"),
        Status::Disabled => ("○", dim(), "disabled"),
        Status::Starting => ("…", dim(), "starting"),
    }
}

fn discovery(server: &Server) -> &'static str {
    if !matches!(server.status, Status::Connected(_)) {
        ""
    } else if server.config.eager {
        "offered"
    } else {
        "found with find_tools"
    }
}

pub(crate) fn state(server: &Server) -> (&'static str, Style, String) {
    let (mark, style, label) = status(server);
    let words = match &server.status {
        Status::Connected(started) => {
            let n = started.tools.len();
            format!(
                "connected · {n} tool{} · {}",
                if n == 1 { "" } else { "s" },
                discovery(server)
            )
        }
        Status::NeedsSignIn => "asks you to sign in".into(),
        Status::Failed(problem) => {
            format!("failed: {}", problem.lines().next().unwrap_or_default())
        }
        _ => label.into(),
    };
    (mark, style, words)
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

    pub(super) fn lines(&self, servers: &[Server], width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(width), usize::from(height));
        let connected = servers
            .iter()
            .filter(|s| matches!(s.status, Status::Connected(_)))
            .count();
        let found = self.found(servers);
        let selected = self.selected.min(found.len().saturating_sub(1));
        let name_width = servers
            .iter()
            .map(|s| s.name.width())
            .max()
            .unwrap_or(0)
            .clamp(6, 24)
            .min(width.saturating_sub(26).max(4));
        let runtime_width = servers
            .iter()
            .map(|s| s.runs().width())
            .max()
            .unwrap_or(0)
            .max(7);
        // Name and status first; reserve the mark, gaps and enabled toggle on every row.
        let room = width.saturating_sub(4 + name_width + 2 + 11 + 2 + 7 + 1);
        let count_width = servers
            .iter()
            .map(|s| s.tools().len())
            .max()
            .unwrap_or(0)
            .to_string()
            .len()
            .max(5);
        let tools = room >= count_width + 2;
        let runtime = room >= count_width + runtime_width + 4;
        let expanded = room >= count_width + runtime_width + 4 + 23 + 12;
        let fields = |[status, count, discovery, runs, target]: [&str; 5], style, run_style| {
            let mut spans = vec![Span::styled(palette::field(status, 9), style)];
            if tools {
                spans.push(Span::styled(format!("{count:>count_width$}  "), style));
            }
            if expanded {
                spans.push(Span::styled(palette::field(discovery, 21), style));
            }
            if runtime {
                spans.push(Span::styled(palette::field(runs, runtime_width), run_style));
            }
            if expanded {
                spans.push(Span::styled(target.to_owned(), dim()));
            }
            spans
        };
        let labels = fields(
            ["STATUS", "TOOLS", "DISCOVERY", "RUNTIME", "TARGET"],
            dim(),
            dim(),
        );
        let header = palette::header(
            "SERVER",
            name_width,
            &Line::from(labels).to_string(),
            "ENABLED",
            width,
        );
        let rows: Vec<palette::Row> = found
            .iter()
            .enumerate()
            .map(|(at, (i, hits))| {
                let server = &servers[*i];
                let (mark, mark_style, label) = status(server);
                let count = match &server.status {
                    Status::Connected(started) => started.tools.len().to_string(),
                    _ => String::new(),
                };
                let on = !matches!(server.status, Status::Disabled);
                let facts = match (at == selected, on) {
                    (true, true) => "‹ on ›",
                    (true, false) => "‹ off ›",
                    (false, true) => "  on  ",
                    (false, false) => "  off  ",
                };
                palette::Row {
                    mark: Some(Span::styled(mark, mark_style)),
                    name: server.name.clone(),
                    hits: hits.clone(),
                    rest: fields(
                        [
                            label,
                            &count,
                            discovery(server),
                            server.runs(),
                            &server.target(),
                        ],
                        mark_style,
                        unsandboxed(server),
                    ),
                    facts: format!("{facts:>7}"),
                    ..palette::Row::default()
                }
            })
            .collect();
        let chosen = found.get(selected).map(|(i, _)| &servers[*i]);
        // What the selected server needs, under the list.
        let mut detail = Vec::new();
        if let Some(server) = chosen {
            if !expanded {
                let target = server.target();
                let metadata = [discovery(server), server.runs(), &target]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                detail.push(Line::styled(metadata, dim()));
            }
            let hint = match &server.status {
                Status::Failed(problem) => Line::styled(
                    problem.lines().take(2).collect::<Vec<_>>().join(" · "),
                    error(),
                ),
                Status::NeedsSignIn => Line::styled(
                    format!(
                        "Enter opens browser sign-in · for another machine: rho mcp login {}",
                        server.name
                    ),
                    dim(),
                ),
                _ => Line::styled(
                    "/mcp grants lists workspace approvals and read-only tools",
                    dim(),
                ),
            };
            detail.push(hint);
        }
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
            header: Some(header),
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
}

/// How a server's `runs` reads: a warning colour when it runs as you, outside the sandbox.
fn unsandboxed(server: &Server) -> Style {
    match server.runs() {
        "unsandboxed" => warn(),
        _ => dim(),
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
            jail: crate::mcp::Jail::default(),
            status,
        }
    }

    fn servers() -> Vec<Server> {
        vec![
            server(
                "exa",
                Status::Connected(Started {
                    tools: Vec::new(),
                    instructions: None,
                }),
            ),
            server("linear", Status::NeedsSignIn),
            server(
                "broken",
                Status::Failed("mcp broken: initialize: refused\nsecond line".into()),
            ),
            server("old", Status::Disabled),
        ]
    }

    #[test]
    fn headers_and_rows_keep_their_columns_when_filtering_or_selecting() {
        let mut servers = servers();
        servers[1].name = "外部サービス👩‍💻-with-a-very-long-name".into();
        let mut picker = McpPicker::default();
        let rows = |picker: &McpPicker, width| {
            picker
                .lines(&servers, width, 12)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
        };
        fn column(line: &str, value: &str) -> usize {
            line.split_once(value).unwrap().0.width()
        }
        for width in [108, 116] {
            let wide = rows(&picker, width);
            for (row, label, value) in [
                (2, "STATUS", "connected"),
                (3, "STATUS", "sign-in"),
                (2, "RUNTIME", "remote"),
                (3, "RUNTIME", "remote"),
                (2, "TARGET", "https:"),
                (3, "TARGET", "https:"),
            ] {
                assert_eq!(column(&wide[1], label), column(&wide[row], value));
            }
            picker.query = "外".into();
            let filtered = rows(&picker, width);
            assert_eq!(filtered[1], wide[1]);
            assert_eq!(column(&filtered[2], "on "), column(&wide[3], "on "));
            assert_eq!(column(&filtered[2], "remote"), column(&wide[3], "remote"));
            picker.query.clear();
        }
        let narrow = rows(&picker, 74);
        assert!(!narrow[1].contains("TARGET"));
        assert!(narrow[1].contains("ENABLED"));
        assert!(narrow[2].contains("connected") && narrow[2].contains("‹ on ›"));
        assert!(
            narrow
                .iter()
                .any(|line| line.contains("https://exa.example/mcp"))
        );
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
            rows[2].contains("✓ exa") && rows[2].contains("connected") && rows[2].contains("0  "),
            "{rows:?}"
        );
        assert!(
            rows[3].contains("! linear") && rows[3].contains("sign-in"),
            "{rows:?}"
        );
        assert!(
            rows[4].contains("✗ broken") && rows[4].contains("failed"),
            "{rows:?}"
        );
        assert!(
            rows[5].contains("○ old") && rows[5].contains("disabled"),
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
