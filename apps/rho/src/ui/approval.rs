//! The focused approval that temporarily occupies the composer: one pending request from the agent's
//! [`Approvals`](manifatura::actions::Approvals), answered by id. It is drawn as a block that waits for you: rho's
//! edge and a warm fill, the question, what it would run, why, then the answers, each with its letter.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use manifatura::actions::{Answer, Request};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::block;
use super::text::plain;
use super::theme::{bright, text, theme};
use super::view::{clip, dim};

/// One choice: its label, a shorter one for narrow terminals, its key and its answer.
struct Choice {
    label: String,
    short: String,
    key: char,
    answer: Answer,
}

pub(crate) struct Ask {
    pub(crate) request: Request,
    choices: Vec<Choice>,
    selected: usize,
}

impl Ask {
    pub(crate) fn new(request: Request) -> Self {
        let session = match request.action.name.as_str() {
            "exec_command" | "write_stdin" => "Allow this command for the session",
            // "Always" holds for the same URL; a redirect asks as a fetch of where it goes.
            "web_fetch" => "Allow this page for the session",
            _ if request.action.is_call() => "Allow this tool for the session",
            _ => "Allow this for the session",
        };
        let mut choices = vec![
            Choice {
                label: "Allow once".into(),
                short: "Once".into(),
                key: 'y',
                answer: Answer::Allow,
            },
            Choice {
                label: session.into(),
                short: "Session".into(),
                key: 'a',
                answer: Answer::AllowAlways,
            },
        ];
        if !request.grants.is_empty() {
            let rules = request.grants.join(", ");
            match request.places.as_slice() {
                [] => choices.push(Choice {
                    label: format!("Always allow {rules}"),
                    short: "Always".into(),
                    key: 'r',
                    answer: Answer::AllowAndRemember,
                }),
                places => {
                    // `r` remembers in the first place, as it does with one; the others take the
                    // first letter of their place that is free.
                    for (i, place) in places.iter().enumerate() {
                        let taken: Vec<char> = choices.iter().map(|c| c.key).collect();
                        let key = match i {
                            0 => 'r',
                            _ => place
                                .chars()
                                .map(|c| c.to_ascii_lowercase())
                                .filter(|c| c.is_ascii_alphabetic())
                                .find(|c| !taken.contains(c) && *c != 'n')
                                .unwrap_or('?'),
                        };
                        choices.push(Choice {
                            label: format!("Always allow {rules} {place}"),
                            short: format!("Always {place}"),
                            key,
                            answer: Answer::AllowAndRememberIn(place.clone()),
                        });
                    }
                }
            }
        }
        choices.push(Choice {
            label: "Deny".into(),
            short: "Deny".into(),
            key: 'n',
            answer: Answer::Deny(None),
        });
        Self {
            request,
            choices,
            selected: 0,
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.request.id
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Option<Answer> {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return None;
        }
        let last = self.choices.len() - 1;
        let choice = match key.code {
            KeyCode::Up => {
                self.selected = self.selected.checked_sub(1).unwrap_or(last);
                return None;
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1) % self.choices.len();
                return None;
            }
            _ if key.kind != KeyEventKind::Press => return None,
            KeyCode::Enter => self.selected,
            KeyCode::Esc => last,
            KeyCode::Char(c) => {
                let c = c.to_ascii_lowercase();
                match c.to_digit(10) {
                    Some(n) if (1..=self.choices.len() as u32).contains(&n) => n as usize - 1,
                    _ => self.choices.iter().position(|choice| choice.key == c)?,
                }
            }
            _ => return None,
        };
        Some(self.choices[choice].answer.clone())
    }

    fn title(&self) -> String {
        let title = self.question();
        match self.request.agent.as_deref() {
            Some(agent) if agent != crate::agent::AGENT_NAME => format!("{agent}: {title}"),
            _ => title,
        }
    }

    fn question(&self) -> String {
        let call = &self.request.action;
        // What the code asking says it is about to do, for an action that is not a tool call.
        if let (false, Some(summary)) = (call.is_call(), &call.summary) {
            let mut chars = summary.chars();
            let first = chars.next().map(|c| c.to_uppercase().collect::<String>());
            return format!("{}{}?", first.unwrap_or_default(), chars.as_str());
        }
        let escalated = call.input["sandbox_permissions"] == "require_escalated";
        match call.name.as_str() {
            "exec_command" if escalated => "Run this command outside the sandbox?".into(),
            "exec_command" => "Run this command?".into(),
            "write_stdin" => format!(
                "Type into command {}, which runs outside the sandbox?",
                call.input["session_id"]
            ),
            "apply_patch" => "Apply this patch?".into(),
            "read" => "Read this file?".into(),
            "web_fetch" => "Fetch this page?".into(),
            name if call.is_call() => format!("Run {name}?"),
            name => format!("Allow {name}?"),
        }
    }

    fn target(&self) -> String {
        let input = &self.request.action.input;
        let field = match self.request.action.name.as_str() {
            "exec_command" => "cmd",
            "write_stdin" => "chars",
            "apply_patch" => "input",
            "read" => "path",
            "glob" | "grep" => "pattern",
            "web_fetch" => "url",
            _ => return input.to_string(),
        };
        match input[field].as_str() {
            Some(value) => value.to_owned(),
            None => input.to_string(),
        }
    }

    fn lines(&self, width: u16, height: u16) -> Vec<Line<'static>> {
        let height = usize::from(height);
        let width = usize::from(width);
        if height == 0 {
            return Vec::new();
        }
        let inner = block::inner(width);
        let theme = theme();
        let target = plain(&self.target(), inner, bright());
        let reason = self
            .request
            .reason
            .as_deref()
            .map(|r| plain(r, inner, dim()))
            .unwrap_or_default();
        // Short terminals keep the selected choice visible; larger ones spend the rest on the target.
        let title_rows = usize::from(height >= 2);
        let target_min = usize::from(height >= 3);
        let hint_rows = usize::from(height >= 4);
        let choices = self
            .choices
            .len()
            .min(height - title_rows - target_min - hint_rows);
        let mut room = height - title_rows - hint_rows - choices;
        let reason_rows = reason.len().min(room.saturating_sub(target_min + 1));
        room -= reason_rows;
        let target_rows = target.len().min(room);
        let spare = room - target_rows;
        let mut rows: Vec<Line<'static>> = Vec::new();
        if title_rows > 0 {
            rows.push(Line::styled(
                clip(&self.title(), inner),
                Style::new().fg(theme.warn).add_modifier(Modifier::BOLD),
            ));
        }
        let truncated = target.len() > target_rows;
        for (i, mut line) in target.into_iter().take(target_rows).enumerate() {
            if truncated && i + 1 == target_rows {
                line.push_span("…");
            }
            rows.push(line);
        }
        rows.extend(reason.into_iter().take(reason_rows));
        if spare >= 1 {
            rows.push(Line::default());
        }
        let first = super::palette::first_shown(self.selected, choices);
        for (i, choice) in self.choices.iter().enumerate().skip(first).take(choices) {
            let chosen = i == self.selected;
            let label = if choice.label.chars().count() + 6 <= inner {
                choice.label.clone()
            } else {
                choice.short.clone()
            };
            let mut line = Line::from(vec![
                Span::styled(
                    format!("{} {} ", if chosen { "›" } else { " " }, choice.key),
                    Style::new()
                        .fg(if chosen { theme.warn } else { theme.bright })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    clip(&label, inner.saturating_sub(4)),
                    match chosen {
                        true => bright().add_modifier(Modifier::BOLD),
                        false => text(),
                    },
                ),
            ]);
            if chosen {
                line = line.style(Style::new().bg(theme.select));
            }
            rows.push(line);
        }
        let mut out: Vec<Line<'static>> = rows
            .into_iter()
            .map(|line| block::row(theme.warn, theme.waiting, line, width))
            .collect();
        if hint_rows > 0 {
            let keys = self
                .choices
                .iter()
                .map(|c| c.key.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            let hint = if width >= 50 {
                format!("↑↓ move · Enter answer · {keys} at once · Esc deny")
            } else {
                "↑↓ · Enter · Esc".to_owned()
            };
            let mut line = Line::from(super::layout::hint_spans(&hint));
            line.spans.insert(0, Span::raw("   "));
            out.push(line);
        }
        out
    }

    pub(super) fn height(&self, width: u16, limit: u16) -> u16 {
        self.lines(width, limit).len() as u16
    }

    pub(super) fn draw(&self, f: &mut Frame, area: Rect) {
        let lines = self.lines(area.width, area.height);
        let height = lines.len() as u16;
        let area = Rect {
            y: area.bottom() - height,
            height,
            ..area
        };
        f.render_widget(Paragraph::new(lines), area);
    }
}

#[cfg(test)]
mod tests {
    use manifatura::{SessionId, ToolCall};

    use super::*;

    fn request(input: serde_json::Value, remember: Option<&str>) -> Request {
        let call = ToolCall {
            id: "1".into(),
            name: "exec_command".into(),
            input,
        };
        let mut r = Request::new(SessionId::from("s"), call).reason("Installs the dependencies.");
        if let Some(rules) = remember {
            r = r.grants([rules]);
        }
        r
    }

    #[test]
    fn a_subagent_asking_names_itself_and_offers_the_tool_to_remember() {
        let call = ToolCall {
            id: "1".into(),
            name: "datadog__execute_code".into(),
            input: serde_json::json!({"code": "return 1"}),
        };
        let r = Request::new(SessionId::from("s.researcher-1"), call)
            .agent("researcher")
            .grants(["mcp__datadog__execute_code"])
            .places(["in this workspace", "everywhere"]);
        let ask = Ask::new(r);
        let text: String = ask
            .lines(110, 14)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("researcher: Run datadog__execute_code?"),
            "{text}"
        );
        assert!(
            text.contains("r Always allow mcp__datadog__execute_code in this workspace"),
            "{text}"
        );
        let main = Ask::new(request(serde_json::json!({"cmd": "ls"}), None).agent("rho"));
        assert_eq!(
            main.title(),
            "Run this command?",
            "the main agent is not named"
        );
    }

    #[test]
    fn each_place_to_remember_in_is_a_choice_with_its_own_key() {
        let input = serde_json::json!({"cmd": "npm run build"});
        let r = request(input, Some("exec_command(npm run build)"))
            .places(["in this workspace", "everywhere"]);
        let mut ask = Ask::new(r);
        let text: String = ask
            .lines(100, 14)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("r Always allow exec_command(npm run build) in this workspace"),
            "{text}"
        );
        assert!(
            text.contains("e Always allow exec_command(npm run build) everywhere"),
            "{text}"
        );
        assert_eq!(
            ask.key(KeyEvent::from(KeyCode::Char('r'))),
            Some(Answer::AllowAndRememberIn("in this workspace".into()))
        );
        assert_eq!(
            ask.key(KeyEvent::from(KeyCode::Char('e'))),
            Some(Answer::AllowAndRememberIn("everywhere".into()))
        );
        assert_eq!(
            ask.key(KeyEvent::from(KeyCode::Char('n'))),
            Some(Answer::Deny(None))
        );
    }

    #[test]
    fn an_escalation_shows_its_command_reason_and_the_rule_to_remember() {
        let input =
            serde_json::json!({"cmd": "npm install", "sandbox_permissions": "require_escalated"});
        let mut ask = Ask::new(request(input, Some("exec_command(npm install)")));
        let rows: Vec<String> = ask.lines(80, 12).iter().map(Line::to_string).collect();
        let text = rows.join("\n");
        assert!(
            text.contains("Run this command outside the sandbox?"),
            "{text}"
        );
        assert!(
            text.contains("npm install") && text.contains("Installs the dependencies."),
            "{text}"
        );
        assert!(
            text.contains("r Always allow exec_command(npm install)"),
            "{text}"
        );
        assert_eq!(
            ask.key(KeyEvent::from(KeyCode::Char('r'))),
            Some(Answer::AllowAndRemember)
        );
        assert_eq!(
            ask.key(KeyEvent::from(KeyCode::Char('a'))),
            Some(Answer::AllowAlways)
        );
        assert_eq!(
            ask.key(KeyEvent::from(KeyCode::Char('4'))),
            Some(Answer::Deny(None))
        );
        assert_eq!(
            ask.key(KeyEvent::from(KeyCode::Esc)),
            Some(Answer::Deny(None))
        );
    }

    #[test]
    fn a_fetch_and_a_redirect_show_the_url_and_offer_its_host() {
        use manifatura::actions::Action;
        let call = ToolCall {
            id: "1".into(),
            name: "web_fetch".into(),
            input: serde_json::json!({"url": "https://docs.rs/serde"}),
        };
        let fetch =
            Ask::new(Request::new(SessionId::from("s"), call).grants(["web_fetch(docs.rs)"]));
        let text = |ask: &Ask| {
            ask.lines(100, 14)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let shown = text(&fetch);
        assert!(shown.contains("Fetch this page?"), "{shown}");
        assert!(shown.contains("https://docs.rs/serde"), "{shown}");
        assert!(
            !shown.contains("{\"url\""),
            "the URL, not the input: {shown}"
        );
        assert!(shown.contains("Allow this page for the session"), "{shown}");
        assert!(
            shown.contains("r Always allow web_fetch(docs.rs)"),
            "{shown}"
        );

        let action = Action::new("web_fetch", serde_json::json!({"url": "https://serde.rs/"}))
            .summary("follow a redirect from docs.rs to https://serde.rs/");
        let redirect =
            Ask::new(Request::new(SessionId::from("s"), action).grants(["web_fetch(serde.rs)"]));
        let shown = text(&redirect);
        assert!(
            shown.contains("Follow a redirect from docs.rs to https://serde.rs/?"),
            "{shown}"
        );
        assert!(shown.contains("Allow this page for the session"), "{shown}");
        assert!(
            shown.contains("r Always allow web_fetch(serde.rs)"),
            "{shown}"
        );
    }

    #[test]
    fn without_a_rule_to_offer_there_are_three_choices() {
        let mut ask = Ask::new(request(serde_json::json!({"cmd": "rm -rf build"}), None));
        assert_eq!(ask.choices.len(), 3);
        assert_eq!(ask.key(KeyEvent::from(KeyCode::Char('r'))), None);
        assert_eq!(
            ask.key(KeyEvent::from(KeyCode::Char('3'))),
            Some(Answer::Deny(None))
        );
        // Short terminals keep the selection visible.
        assert_eq!(ask.key(KeyEvent::from(KeyCode::Up)), None);
        let rows: Vec<String> = ask.lines(30, 4).iter().map(Line::to_string).collect();
        assert!(rows.iter().any(|r| r.contains("› n ")), "{rows:?}");
    }
}
