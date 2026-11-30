//! The editable rows below the terminal's scrollback.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Padding};
use tracing::Level as LogLevel;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::sidebar::{WIDTH as SIDEBAR, meter};
use super::theme::{error, selected, warn};
use super::view::{accent, clip, dim, prompt_text_width, tokens, user_message_style};
use super::{Activity, App, LOG_BUTTON, LOG_PANEL, SPINNER, ago};

pub(super) fn conversation_area(area: Rect) -> Rect {
    let margin = match area.width {
        0..=4 => 0,
        5..=79 => 1,
        _ => 2,
    };
    Rect {
        x: area.x + margin,
        width: area.width - 2 * margin,
        ..area
    }
}

/// Take rows from the top of the remaining area.
fn take(area: &mut Rect, count: u16) -> Rect {
    let height = count.min(area.height);
    let taken = Rect { height, ..*area };
    area.y += height;
    area.height -= height;
    taken
}

/// Keep the filename visible when its parent directories exceed the menu width.
fn path_label(path: &str, width: usize) -> String {
    if path.width() <= width {
        return path.to_owned();
    }
    let mut room = width.saturating_sub(1);
    let mut start = path.len();
    for (i, ch) in path.char_indices().rev() {
        let cells = ch.width().unwrap_or(0);
        if cells > room {
            break;
        }
        room -= cells;
        start = i;
    }
    format!("…{}", &path[start..])
}

impl App {
    pub(super) fn pane_height(&self, width: u16, height: u16) -> u16 {
        if self.connect.is_some() {
            return 4.min(height);
        }
        let limit = (height / 2)
            .clamp(6, 12)
            .min(height.saturating_sub(2).max(1));
        if let Some(ask) = self.asks.front() {
            return ask.height(width, limit);
        }
        if self.resume_pick.is_some() {
            return (self.sessions.len() + 2).min(usize::from(limit)) as u16;
        }
        if let Some(rewind) = &self.rewind {
            return rewind.height(width, limit);
        }
        if let Some(tasks) = &self.tasks {
            return self.tasks_height(tasks, height, limit);
        }
        if let Some(pick) = &self.skills_pick {
            return pick.height(width, limit);
        }
        if let (Some(pick), Some(ready)) = (&self.mcp_pick, &self.ready) {
            return pick.height(&ready.servers, width, limit);
        }
        if let Some(pick) = &self.model_pick {
            return pick.height(width, limit);
        }
        let mut editor_width = conversation_area(Rect::new(0, 0, width, height)).width;
        if self.sidebar_shown(width) {
            editor_width -= SIDEBAR + 1;
        }
        let editor = self.editor_rows(editor_width);
        let logs = if self.logs_open {
            self.log.len().clamp(1, LOG_PANEL) + 1
        } else {
            0
        };
        let strip = self.strip_rows();
        let extras =
            logs + strip + self.completions().len() + usize::from(self.files.hint().is_some());
        // Leave a blank row between the transcript and the controls when space permits.
        let rows = (editor + 2 + extras.min(usize::from(limit)) as u16).min(limit);
        if self.sidebar_shown(width) {
            // The sidebar takes as many rows as it has, up to half the screen, above the footer.
            let wanted = self.sidebar_lines().len() as u16 + 2;
            return rows.max(wanted.min(height / 2).min(height.saturating_sub(2)));
        }
        rows
    }

    fn editor_rows(&self, width: u16) -> u16 {
        let columns = prompt_text_width(width.into());
        let mut rows = 0;
        for line in self.input.lines() {
            rows += line.width().div_ceil(columns).max(1);
            if rows >= 6 {
                return 8;
            }
        }
        rows as u16 + 2
    }

    pub(super) fn draw(&mut self, f: &mut Frame) {
        let mut rows = f.area();
        if let (Some(dialog), Some(ready)) = (&self.connect, &self.ready) {
            f.render_widget(
                ratatui::widgets::Paragraph::new(dialog.prompt(&ready.connection))
                    .wrap(ratatui::widgets::Wrap { trim: false }),
                rows,
            );
            return;
        }
        if let Some(ask) = self.asks.front() {
            self.log_button = None;
            self.tasks_button = None;
            self.task_rows.clear();
            ask.draw(f, rows);
            return;
        }
        if let Some(selected) = self.resume_pick {
            self.tasks_button = None;
            self.task_rows.clear();
            self.draw_sessions(f, rows, selected);
            return;
        }
        if let Some(rewind) = &self.rewind {
            self.log_button = None;
            self.tasks_button = None;
            rewind.draw(f, rows);
            return;
        }
        self.task_rows.clear();
        if let Some(pick) = &self.skills_pick {
            self.log_button = None;
            self.tasks_button = None;
            pick.draw(f, rows);
            return;
        }
        if let (Some(pick), Some(ready)) = (&self.mcp_pick, &self.ready) {
            self.log_button = None;
            self.tasks_button = None;
            pick.draw(&ready.servers, f, rows);
            return;
        }
        if let Some(pick) = &self.model_pick {
            self.log_button = None;
            self.tasks_button = None;
            pick.draw(f, rows);
            return;
        }
        if self.tasks.is_some() {
            self.log_button = None;
            self.tasks_button = None;
            self.draw_tasks(f, rows);
            return;
        }
        // The footer spans the width; the sidebar, when it shows, takes the right of the rows above it.
        let footer_row = (rows.height >= 2).then(|| {
            rows.height -= 1;
            Rect {
                y: rows.bottom(),
                height: 1,
                ..rows
            }
        });
        let show_sidebar = self.sidebar_shown(rows.width);
        rows = conversation_area(rows);
        if show_sidebar {
            let side = Rect {
                x: rows.right() - SIDEBAR,
                width: SIDEBAR,
                ..rows
            };
            rows.width -= SIDEBAR + 1;
            self.draw_sidebar(f, side);
        }
        let width = rows.width as usize;
        // Budget the editor first. Suggestions and logs only use spare rows.
        let reserved = if self.files.active() && rows.height >= 4 {
            2
        } else {
            0
        };
        let editor = self
            .editor_rows(rows.width)
            .min(rows.height.saturating_sub(reserved));
        let mut spare = rows.height - editor;
        let completions = self.completions();
        let hint = self.files.hint();
        let menu = (completions.len() + usize::from(hint.is_some())).min(spare as usize) as u16;
        spare -= menu;
        // The agents strip, right over the composer, while there are subagents.
        let strip = (self.strip_rows() as u16).min(spare);
        spare -= strip;
        let logs = if self.logs_open {
            (1 + self.log.len().clamp(1, LOG_PANEL)).min(spare as usize) as u16
        } else {
            0
        };
        take(&mut rows, spare - logs);
        let picked = self.picked.min(completions.len().saturating_sub(1));
        let first = (picked + 1).saturating_sub(menu as usize);
        if let Some(hint) = hint
            && menu > 0
        {
            f.render_widget(Line::styled(format!("  {hint}"), dim()), take(&mut rows, 1));
        }
        for (i, completion) in completions
            .iter()
            .enumerate()
            .skip(first)
            .take(menu as usize)
        {
            let (mark, style) = if i == picked {
                ("› ", accent())
            } else {
                ("  ", Style::new())
            };
            let row = take(&mut rows, 1);
            if i == picked {
                f.render_widget(Line::styled(" ".repeat(row.width.into()), selected()), row);
            }
            let line = if self.files.active() {
                Line::styled(
                    format!(
                        "{mark}{}",
                        path_label(&completion.label, width.saturating_sub(2))
                    ),
                    style,
                )
            } else {
                Line::from(vec![
                    Span::styled(format!("{mark}{:<18}", completion.label), style),
                    Span::styled(completion.about.as_str(), dim()),
                ])
            };
            f.render_widget(line, row);
        }
        if logs > 0 {
            f.render_widget(
                Line::styled("─ Log · Ctrl-L to close", dim()),
                take(&mut rows, 1),
            );
            if self.log.is_empty() && logs > 1 {
                f.render_widget(
                    Line::styled("  Nothing logged yet", dim()),
                    take(&mut rows, 1),
                );
            }
            for line in self
                .log
                .iter()
                .skip(self.log.len().saturating_sub(usize::from(logs - 1)))
            {
                let style = match line.level {
                    LogLevel::ERROR => error(),
                    LogLevel::WARN => warn(),
                    _ => dim(),
                };
                f.render_widget(
                    Line::styled(clip(&line.text, width), style),
                    take(&mut rows, 1),
                );
            }
        }
        if strip > 0 {
            for line in self.strip_lines(width).into_iter().take(strip.into()) {
                f.render_widget(line, take(&mut rows, 1));
            }
        }
        self.draw_composer(f, take(&mut rows, editor));
        if let Some(footer) = footer_row {
            self.draw_footer(f, footer);
        }
    }

    fn draw_sessions(&mut self, f: &mut Frame, mut rows: Rect, selected: usize) {
        self.log_button = None;
        let needed = (self.sessions.len() + 2).min(rows.height.into()) as u16;
        let unused = rows.height - needed;
        take(&mut rows, unused);
        f.render_widget(
            Line::styled("Resume a session", accent()),
            take(&mut rows, 1),
        );
        let count = usize::from(rows.height.saturating_sub(1));
        let first = (selected + 1).saturating_sub(count);
        let current = self.ready.as_ref().map(|ready| ready.session.id());
        for (i, session) in self.sessions.iter().enumerate().skip(first).take(count) {
            let (mark, style) = if selected == i {
                ("› ", accent())
            } else {
                ("  ", Style::new())
            };
            let current = if current == Some(&session.id) {
                " · current"
            } else {
                ""
            };
            let age = format!("  {}{current}", ago(session.updated));
            let available = (rows.width as usize).saturating_sub(2 + age.len());
            let row = Line::from(vec![
                Span::styled(mark, style),
                // Its title, or for a session never named, its id.
                Span::styled(
                    clip(
                        session.label.as_deref().unwrap_or(session.id.as_str()),
                        available,
                    ),
                    style,
                ),
                Span::styled(age, dim()),
            ]);
            f.render_widget(row, take(&mut rows, 1));
        }
        let hint = match self.sessions.get(selected).filter(|_| self.resume_delete) {
            Some(session) => Line::styled(
                format!(
                    "Delete {}? Enter or y deletes it, with its subagents · any other key keeps it",
                    session.label.as_deref().unwrap_or(session.id.as_str())
                ),
                super::theme::warn(),
            ),
            None => Line::styled(
                "↑↓ select · Enter resume · Ctrl-D delete · Esc cancel",
                dim(),
            ),
        };
        f.render_widget(hint, take(&mut rows, 1));
    }

    fn draw_composer(&mut self, f: &mut Frame, area: Rect) {
        let block = Block::new()
            .style(user_message_style())
            .padding(Padding::vertical(u16::from(area.height >= 3)));
        let inner = block.inner(area);
        f.render_widget(block, area);
        let gutter = inner.width.min(2);
        f.render_widget(Span::styled("›", accent()), inner);
        let width = (prompt_text_width(inner.width.into()) as u16).min(inner.width - gutter);
        if width == 0 {
            return;
        }
        let placeholder = match self.viewing.and_then(|i| self.children.get(i)) {
            Some(child) if child.finished.is_none() => {
                format!("Message {}… it reads it before its next step", child.agent)
            }
            Some(child) => format!(
                "{} has finished · Esc goes back to the session",
                child.agent
            ),
            None if self.view.is_busy() => "Steer the agent…".into(),
            None => "Ask rho…".into(),
        };
        self.input.set_placeholder_text(placeholder);
        f.render_widget(
            &self.input,
            Rect {
                x: inner.x + gutter,
                width,
                ..inner
            },
        );
    }

    /// Use the same leading separator as a finished transcript item, space permitting.
    pub(super) fn transcript_preview(&self, width: usize, available: usize) -> Vec<Line<'static>> {
        if available == 0 {
            return Vec::new();
        }
        let mut lines = self.view.live_lines(width, available);
        if lines.is_empty() {
            // The calls running now, as trees above the spinner, their latest lines when they do not fit.
            let mut running = self.view.running_lines(width);
            let room = available.saturating_sub(2);
            if running.len() > room {
                running.drain(..running.len() - room);
            }
            lines = running;
            let activity = self.activity_line(width);
            if activity.spans.is_empty() {
                return lines;
            }
            lines.push(activity);
        }
        if lines.len() < available {
            lines.insert(0, Line::default());
        }
        lines
    }

    fn activity_line(&self, width: usize) -> Line<'static> {
        if !self.asks.is_empty() {
            return Line::default();
        }
        if self.armed {
            return Line::styled("Press Ctrl-C again to quit", warn());
        }
        let label = if self.ready.is_none() {
            "Opening workspace…".into()
        } else {
            match self.view.activity {
                Activity::Idle => return Line::default(),
                Activity::Thinking => "Thinking".into(),
                Activity::Generating => "Writing".into(),
                Activity::Running => self.view.running_label(),
            }
        };
        let time = self.view.since.map_or_else(String::new, |since| {
            format!(" · {}s", since.elapsed().as_secs())
        });
        Line::from(vec![
            Span::styled(format!("{} ", SPINNER[self.tick % SPINNER.len()]), accent()),
            Span::raw(clip(
                &label,
                width.saturating_sub(2 + Line::raw(&time).width()),
            )),
            Span::styled(time, dim()),
        ])
    }

    fn draw_footer(&mut self, f: &mut Frame, area: Rect) {
        self.log_button = None;
        if area.is_empty() {
            return;
        }
        let button_width = LOG_BUTTON.len() as u16;
        let body = if self.logs && area.width > button_width + 10 {
            let button = Rect {
                x: area.right() - button_width,
                width: button_width,
                ..area
            };
            f.render_widget(
                Line::styled(LOG_BUTTON, Style::new().add_modifier(Modifier::REVERSED)),
                button,
            );
            self.log_button = Some(button);
            Rect {
                width: area.width - button_width - 1,
                ..area
            }
        } else {
            area
        };
        let mut parts = Vec::new();
        if !self.model.is_empty() {
            parts.extend([
                self.model.clone(),
                format!("{} effort", self.effort_label()),
            ]);
        }
        // The context as a meter, coloured as it fills: from 80% and from 95%.
        let mut warn = None;
        match self.context {
            Some((used, Some(window))) => {
                let (bar, style) = meter(used, window, 8);
                parts.push(format!("{bar} context"));
                warn = Some((parts.len() - 1, style));
            }
            Some((used, None)) => parts.push(format!("{} context", tokens(used))),
            None => {}
        }
        parts.retain(|p| !p.is_empty());
        let running = self.running_tasks();
        let tasks_at = (running > 0).then(|| {
            parts.push(format!("{running} in background"));
            parts.len() - 1
        });
        // OpenAI asks apps on the plan to say so.
        if let Some(ready) = &self.ready {
            parts.push(ready.connection.label().into());
        }
        // A subagent shown: where you are, and how to get back.
        let viewing = self.viewing.and_then(|i| self.children.get(i));
        if let Some(child) = viewing {
            parts.clear();
            if let Some(model) = &child.status.model {
                parts.push(model.clone());
            }
            parts.extend([
                "‹ main".into(),
                format!("{} subagent", child.agent),
                child.state(),
            ]);
        }
        let mut left = parts.join(" · ");
        let at = |parts: &[String], at: usize| {
            let before = parts[..at]
                .iter()
                .map(|p| Line::raw(p.as_str()).width() + 3)
                .sum::<usize>();
            Rect {
                x: body.x + before as u16,
                width: Line::raw(parts[at].as_str()).width() as u16,
                ..body
            }
        };
        let warn = warn
            .filter(|_| viewing.is_none())
            .map(|(i, style)| (at(&parts, i), parts[i].clone(), style));
        // The tasks label answers clicks.
        self.tasks_button = tasks_at
            .filter(|_| viewing.is_none())
            .map(|i| at(&parts, i));
        let tasks = self.tasks_button.is_some() || !self.children.is_empty();
        let hint = if self.strip.is_some() {
            "↑↓ select · Enter show · t tasks · Esc back"
        } else if viewing.is_some() {
            "← → agents · ↓ list · Esc back to main"
        } else if self.files.active() {
            "↑↓ select · Tab/Enter insert · Esc close"
        } else if self.view.is_busy() && body.width < 65 {
            "Esc interrupt"
        } else if self.view.is_busy() {
            "Enter steer · Esc interrupt"
        } else if !self.completions().is_empty() {
            "↑↓ select · Tab complete · Esc close"
        } else if self.has_agents() {
            "← → agents · ↓ list · / commands"
        } else if tasks {
            "↓ tasks · @ files · / commands"
        } else {
            "@ files · / commands"
        };
        let gap = (body.width as usize)
            .saturating_sub(Line::raw(&left).width() + Line::raw(hint).width());
        if gap > 0 {
            left.push_str(&" ".repeat(gap));
            left.push_str(hint);
        }
        let replaced =
            gap == 0 && viewing.is_none() && (self.view.is_busy() || self.files.active());
        if replaced {
            left = hint.to_owned();
            self.tasks_button = None;
        }
        if let Some(button) = &mut self.tasks_button {
            // Clipped to what is drawn.
            button.width = button.width.min(body.right().saturating_sub(button.x));
        }
        f.render_widget(Line::styled(left, dim()), body);
        if let Some((mut area, text, style)) = warn.filter(|_| !replaced) {
            area.width = area.width.min(body.right().saturating_sub(area.x));
            f.render_widget(Line::styled(text, style), area);
        }
    }
}
