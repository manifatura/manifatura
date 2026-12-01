//! The full-height session sidebar, docked on wide screens and overlaid on narrow ones.

use crossterm::event::{Event as Input, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use super::App;
use super::tasks::Task;
use super::theme::{accent, agent, dim, error, ok, theme, warn};
use super::view::tokens;

const WIDTH: u16 = 36;
const DOCK_AT: u16 = 100;

/// The context used, as a meter of `cells` cells and the share, coloured as it fills: from 80% and from 95%.
pub(super) fn meter(used: u64, window: u32, cells: usize) -> (String, ratatui::style::Style) {
    let share = used * 100 / u64::from(window).max(1);
    let full = ((share as usize * cells).div_ceil(100)).min(cells);
    let style = match share {
        95.. => error(),
        80.. => warn(),
        _ => ok(),
    };
    (
        format!("{}{} {share}%", "▰".repeat(full), "▱".repeat(cells - full)),
        style,
    )
}

impl App {
    /// Handle sidebar shortcuts and consume hits on the pane before they reach anything behind it.
    pub(super) fn sidebar_input(&mut self, input: &Input) -> bool {
        match input {
            Input::Key(key) if key.kind != KeyEventKind::Release => {
                let page = usize::from(self.sidebar_area.height);
                match (key.modifiers, key.code) {
                    (KeyModifiers::CONTROL, KeyCode::Char('b')) => self.sidebar = !self.sidebar,
                    (KeyModifiers::SHIFT, KeyCode::PageUp) if self.sidebar => {
                        self.sidebar_top = self.sidebar_top.saturating_sub(page)
                    }
                    (KeyModifiers::SHIFT, KeyCode::PageDown) if self.sidebar => {
                        self.sidebar_top = self.sidebar_top.saturating_add(page)
                    }
                    _ => return false,
                }
                self.armed = false;
            }
            Input::Mouse(event) if self.sidebar => {
                let at = (event.column, event.row).into();
                if !self.sidebar_area.contains(at) || self.bar_area.contains(at) {
                    return false;
                }
                match event.kind {
                    MouseEventKind::ScrollUp => {
                        self.sidebar_top = self.sidebar_top.saturating_sub(3)
                    }
                    MouseEventKind::ScrollDown => {
                        self.sidebar_top = self.sidebar_top.saturating_add(3)
                    }
                    MouseEventKind::Up(_) => {
                        self.transcript.cancel_drag();
                        self.beside.cancel_drag();
                    }
                    _ => {}
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn sidebar_layout(&self, screen: Rect) -> (Rect, Rect) {
        if !self.sidebar {
            return (screen, Rect::default());
        }
        let width = WIDTH.min(screen.width);
        let side = Rect::new(screen.right() - width, screen.y, width, screen.height);
        let main = if screen.width >= DOCK_AT {
            Rect {
                width: screen.width - width,
                ..screen
            }
        } else {
            screen
        };
        (main, side)
    }

    pub(super) fn sidebar_lines(&self) -> Vec<Line<'static>> {
        let heading = |name: String| Line::styled(name, dim().add_modifier(Modifier::BOLD));
        let mut out = vec![heading("SESSION".into())];
        let (model, effort, context) = match self.viewing.and_then(|i| self.children.get(i)) {
            Some(child) => (
                child.status.model.as_deref().unwrap_or(""),
                child.status.reasoning,
                Some((child.status.context_tokens, child.status.context_window)),
            ),
            None => (self.model.as_str(), self.effort, self.context),
        };
        let effort = format!(" · {}", crate::agent::effort_label(effort));
        out.push(Line::from(vec![
            Span::raw(model.to_owned()),
            Span::styled(effort, dim()),
        ]));
        match context {
            Some((used, Some(window))) => {
                let (bar, style) = meter(used, window, 16);
                out.push(Line::styled(bar, style));
                out.push(Line::styled(
                    format!("{} of {}", tokens(used), tokens(window.into())),
                    dim(),
                ));
            }
            Some((used, None)) => out.push(Line::styled(format!("{} used", tokens(used)), dim())),
            None => {}
        }
        let view = self.main_view_ref();
        let plan = view.plan();
        if !plan.is_empty() {
            let done = plan.iter().filter(|(_, s)| s == "completed").count();
            out.push(Line::default());
            out.push(heading(format!("PLAN {done}/{}", plan.len())));
            for (step, status) in plan {
                let (mark, style) = match status.as_str() {
                    "completed" => ("✓ ", dim()),
                    "in_progress" => ("● ", accent()),
                    _ => ("○ ", ratatui::style::Style::new()),
                };
                out.push(Line::styled(format!("{mark}{step}"), style));
            }
        }
        let changes = view.changes();
        if !changes.is_empty() {
            out.push(Line::default());
            out.push(heading("CHANGES".into()));
            for (file, (added, removed)) in changes.iter() {
                out.push(Line::from(vec![
                    Span::raw(file.to_owned()),
                    Span::styled(format!(" +{added}"), ok()),
                    Span::styled(format!(" −{removed}"), error()),
                ]));
            }
        }
        let tasks = self.task_list();
        if !tasks.is_empty() {
            out.push(Line::default());
            out.push(heading("TASKS".into()));
            for task in &tasks {
                let line = match task {
                    Task::Command(p) => {
                        let (mark, style) = match p.exit {
                            None => ("● ", ok()),
                            Some(0) => ("○ ", dim()),
                            Some(_) => ("✗ ", error()),
                        };
                        Line::from(vec![
                            Span::styled(mark, style),
                            Span::raw(p.command.replace('\n', " ↵ ")),
                            Span::styled(format!(" · {}", p.id), dim()),
                        ])
                    }
                    Task::Earlier(_) => continue,
                    Task::Subagent(i) => {
                        let child = &self.children[*i];
                        let mark = if child.finished.is_none() {
                            "↳ "
                        } else {
                            "✓ "
                        };
                        Line::from(vec![
                            Span::styled(mark, agent()),
                            Span::raw(child.agent.clone()),
                            Span::styled(format!(" · {}", child.state()), dim()),
                        ])
                    }
                };
                out.push(line);
            }
        }
        if let Some(ready) = &self.ready {
            if !ready.servers.is_empty() {
                out.push(Line::default());
                out.push(heading("MCP".into()));
                for server in &ready.servers {
                    let (mark, style, words) = super::mcp::state(server);
                    let words = match &server.status {
                        crate::mcp::Status::Connected(started) => {
                            format!("{} tools", started.tools.len())
                        }
                        _ => words,
                    };
                    out.push(Line::from(vec![
                        Span::styled(format!("{mark} "), style),
                        Span::raw(server.name.clone()),
                        Span::styled(format!(" · {words}"), dim()),
                    ]));
                }
            }
            if !ready.skills.is_empty() {
                out.push(Line::default());
                out.push(heading("SKILLS".into()));
                for skill in ready.skills.skills() {
                    let visibility = ready.skills.visibility(&skill.name).as_str();
                    out.push(Line::from(vec![
                        Span::raw(skill.name.clone()),
                        Span::styled(format!(" · {visibility}"), dim()),
                    ]));
                }
            }
        }
        out
    }

    pub(super) fn draw_sidebar(&mut self, f: &mut Frame, area: Rect) {
        self.sidebar_area = area;
        if area.is_empty() {
            return;
        }
        f.render_widget(ratatui::widgets::Clear, area);
        let rule = theme().rule;
        for y in area.top()..area.bottom() {
            f.render_widget(
                Span::styled("│", ratatui::style::Style::new().fg(rule)),
                Rect {
                    y,
                    height: 1,
                    width: 1,
                    ..area
                },
            );
        }
        let width = area.width.saturating_sub(2);
        let mut rows = Vec::new();
        for line in self.sidebar_lines() {
            if line.width() <= usize::from(width) {
                rows.push(line);
            } else {
                let style = line.style;
                rows.extend(
                    super::text::wrap(line.spans, width.into(), "")
                        .into_iter()
                        .map(|l| l.style(style)),
                );
            }
        }
        self.sidebar_top = self
            .sidebar_top
            .min(rows.len().saturating_sub(area.height.into()));
        for (i, line) in rows
            .into_iter()
            .skip(self.sidebar_top)
            .take(area.height.into())
            .enumerate()
        {
            f.render_widget(
                line,
                Rect {
                    x: area.x + 2,
                    y: area.y + i as u16,
                    width: area.width.saturating_sub(2),
                    height: 1,
                },
            );
        }
    }
}
