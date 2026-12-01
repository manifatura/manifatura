//! The pinned controls below the scrollable transcript.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Padding};
use tracing::Level as LogLevel;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::Completion;
use super::palette;
use super::sidebar::{WIDTH as SIDEBAR, meter};
use super::theme::{error, theme, warn};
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
        // An action waits as a block by the composer, the footer under it.
        if let Some(lines) = self.action_lines(
            conversation_area(Rect::new(0, 0, width, height))
                .width
                .into(),
        ) {
            return (lines.len() as u16 + 1).min(height);
        }
        let limit = (height / 2)
            .clamp(6, 12)
            .min(height.saturating_sub(2).max(1));
        if let Some(ask) = self.asks.front() {
            return ask.height(width, limit);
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
        let extras = logs
            + strip
            + self
                .completion_lines(&self.dock_completions(), self.picked, editor_width.into())
                .len()
            + usize::from(self.files.hint().is_some());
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

    #[cfg(test)]
    pub(super) fn draw(&mut self, f: &mut Frame) {
        self.draw_controls(f, f.area());
    }

    pub(super) fn draw_controls(&mut self, f: &mut Frame, mut rows: Rect) {
        let width = conversation_area(rows).width.into();
        if let Some(lines) = self.action_lines(width) {
            let footer = Rect {
                y: rows.bottom().saturating_sub(1),
                height: 1,
                ..rows
            };
            rows.height = rows.height.saturating_sub(1);
            let top = rows.bottom().saturating_sub(lines.len() as u16).max(rows.y);
            f.render_widget(
                ratatui::widgets::Paragraph::new(lines),
                conversation_area(Rect {
                    y: top,
                    height: rows.bottom() - top,
                    ..rows
                }),
            );
            self.draw_footer(f, footer);
            return;
        }
        if let Some(ask) = self.asks.front() {
            self.log_button = None;
            self.tasks_button = None;
            self.task_rows.clear();
            ask.draw(f, rows);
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
        let mut composer_band = rows;
        rows = conversation_area(rows);
        if show_sidebar {
            let side = Rect {
                x: rows.right() - SIDEBAR,
                width: SIDEBAR,
                ..rows
            };
            rows.width -= SIDEBAR + 1;
            composer_band.width = side.x - composer_band.x;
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
        let status_rows = u16::from(spare > 0 && self.view.verbosity == super::Verbosity::Normal);
        spare -= status_rows;
        let completions = self.dock_completions();
        let hint = self.files.hint();
        let picked = self.picked.min(completions.len().saturating_sub(1));
        let menu_lines = self.completion_lines(&completions, picked, width);
        let menu = (menu_lines.len() + usize::from(hint.is_some())).min(spare as usize) as u16;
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
        if let Some(hint) = hint
            && menu > 0
        {
            f.render_widget(
                Line::styled(format!("   {hint}"), dim()),
                take(&mut rows, 1),
            );
        }
        let room = usize::from(menu) - usize::from(hint.is_some() && menu > 0);
        let at = menu_lines
            .iter()
            .position(|(i, _)| *i == Some(picked))
            .unwrap_or(0);
        let first = (at + 1).saturating_sub(room);
        for (_, line) in menu_lines.into_iter().skip(first).take(room) {
            f.render_widget(line, take(&mut rows, 1));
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
        if status_rows > 0 {
            f.render_widget(self.activity_line(width), take(&mut rows, status_rows));
        }
        let content = take(&mut rows, editor);
        self.draw_composer(
            f,
            content,
            Rect {
                y: content.y,
                height: content.height,
                ..composer_band
            },
        );
        if let Some(footer) = footer_row {
            self.draw_footer(f, footer);
        }
    }

    /// A pending sign-in or session deletion, shown by the composer.
    pub(super) fn action_lines(&self, width: usize) -> Option<Vec<Line<'static>>> {
        let theme = theme();
        let inner = super::block::inner(width);
        if self.resume_delete {
            let found = self.resume_found();
            let (index, _) = found.get(self.resume_pick?)?;
            let session = &self.sessions[*index];
            let current = self
                .ready
                .as_ref()
                .is_some_and(|ready| ready.session.id() == &session.id);
            let selected = Style::new().bg(theme.select).add_modifier(Modifier::BOLD);
            let mut body = Vec::new();
            if current {
                body.push(Line::styled("A new session will start.", dim()));
            }
            body.push(Line::from(vec![
                Span::styled(" Enter/y ", selected.fg(theme.accent)),
                Span::styled("Delete ", selected.fg(theme.bright)),
                Span::raw("   "),
                Span::styled(
                    "n/Esc ",
                    Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
                ),
                Span::raw("Keep it"),
            ]));
            let block = super::block::Block::new(
                "delete",
                theme.error,
                vec![
                    Span::styled(
                        session
                            .label
                            .as_deref()
                            .unwrap_or(session.id.as_str())
                            .to_owned(),
                        Style::new().fg(theme.bright),
                    ),
                    Span::styled("  and its subagents' sessions", dim()),
                ],
            )
            .fill(theme.waiting)
            .body(body);
            let mut lines = vec![Line::default()];
            lines.extend(block.lines(width));
            return Some(lines);
        }
        let (block, keys) = if let Some(crate::connect::Dialog::Key(key)) = &self.connect {
            key_block(key, inner)
        } else if let Some(sign) = &self.mcp_sign {
            let mut body = vec![
                Line::default(),
                Line::raw(
                    "Opened the sign-in in your browser. On another machine, open this there:",
                ),
                Line::styled(clip(&sign.url, inner), Style::new().fg(theme.info)),
                Line::default(),
                Line::raw("then paste the address the browser ends on:"),
                Line::from(vec![
                    Span::styled(
                        clip(&sign.address, inner.saturating_sub(2)),
                        Style::new().fg(theme.bright),
                    ),
                    Span::styled(" ", Style::new().bg(theme.text)),
                ]),
            ];
            if let Some(problem) = &sign.problem {
                body.push(Line::styled(
                    clip(problem, inner),
                    Style::new().fg(theme.error),
                ));
            }
            let block = super::block::Block::new(
                "sign in",
                theme.accent,
                vec![
                    Span::styled(sign.name.clone(), Style::new().fg(theme.bright)),
                    Span::styled("  ›  waiting for your browser", dim()),
                ],
            )
            .fill(theme.waiting)
            .facts(super::tasks::duration(sign.started.elapsed().as_secs()))
            .status(super::block::Status::Running)
            .body(body);
            (block, "Enter use the pasted address · Esc cancel")
        } else {
            return None;
        };
        let mut lines = vec![Line::default()];
        lines.extend(block.lines(width));
        let mut hint = vec![Span::raw("   ")];
        hint.extend(hint_spans(keys));
        lines.push(Line::from(hint));
        Some(lines)
    }

    /// What the command bar shows, if it is open: the list a command or a shortcut opened, or the commands as you
    /// type one after `/`. At most `height` lines, `width` wide.
    pub(super) fn bar_lines(&mut self, width: usize, height: usize) -> Option<Vec<Line<'static>>> {
        let (w, h) = (width as u16, height as u16);
        if let (Some(dialog), Some(ready)) = (&self.connect, &self.ready)
            && !matches!(dialog, crate::connect::Dialog::Key(_))
        {
            return Some(connect_list(dialog, &ready.connection, width, height));
        }
        if self.resume_pick.is_some() {
            return (!self.resume_delete).then(|| self.sessions_lines(width, height));
        }
        if let Some(rewind) = &self.rewind {
            return Some(rewind.lines(w, h));
        }
        if self.tasks.is_some() {
            return Some(self.tasks_lines(width, height));
        }
        if let Some(pick) = &self.skills_pick {
            return Some(pick.lines(w, h));
        }
        if let Some(listing) = &self.listing {
            return Some(listing.lines(w, h));
        }
        if let (Some(pick), Some(ready)) = (&self.mcp_pick, &self.ready) {
            return Some(pick.lines(&ready.servers, w, h));
        }
        if let Some(pick) = &self.model_pick {
            return Some(pick.lines(w, h));
        }
        if self.commanding() {
            return Some(self.commands_lines(width, height));
        }
        None
    }

    /// The completions drawn over the composer: files after `@`; commands go to the command bar.
    fn dock_completions(&self) -> Vec<Completion> {
        match self.commanding() {
            true => Vec::new(),
            false => self.completions(),
        }
    }

    /// Whether the composer holds a command being typed, which the command bar shows.
    pub(super) fn commanding(&self) -> bool {
        self.asks.is_empty()
            && !self.files.active()
            && matches!(self.input.lines(), [line] if line.starts_with('/'))
            && !self.completions().is_empty()
    }

    /// The commands matching what is typed after `/`, under the line as typed.
    fn commands_lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let theme = theme();
        let completions = self.completions();
        let picked = self.picked.min(completions.len().saturating_sub(1));
        let mut out = vec![Line::from(vec![
            Span::styled(
                " › ",
                Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(self.text(), Style::new().fg(theme.bright)),
            Span::styled(" ", Style::new().bg(theme.text)),
        ])];
        out.push(Line::default());
        let menu = self.completion_lines(&completions, picked, width);
        let room = height.saturating_sub(4).max(1);
        let at = menu
            .iter()
            .position(|(i, _)| *i == Some(picked))
            .unwrap_or(0);
        let first = (at + 1).saturating_sub(room);
        out.extend(menu.into_iter().skip(first).take(room).map(|(_, l)| l));
        // Filled to the bar's height, the keys at its bottom.
        let pad = height.saturating_sub(out.len() + 1);
        out.extend(std::iter::repeat_n(Line::default(), pad));
        out.push(Line::from(
            [Span::raw("   ")]
                .into_iter()
                .chain(hint_spans("↑↓ move · Tab complete · Enter run · Esc close"))
                .collect::<Vec<_>>(),
        ));
        out
    }

    /// The command bar, at the top over the conversation, framed: whatever list is open.
    pub(super) fn draw_bar(&mut self, f: &mut Frame, screen: Rect, bottom: u16) {
        self.task_rows.clear();
        if screen.width < 20 || screen.height < 5 {
            return;
        }
        let margin = if screen.width >= 100 { 4 } else { 1 };
        let width = (screen.width - 2 * margin).min(120);
        // Up to two thirds of the screen, above the composer; on a short screen, over it too, above the footer.
        // The same height whatever it holds: two thirds of the screen, 10 to 30 rows, above the composer.
        let most = match bottom >= 12 {
            true => (screen.height * 2 / 3).clamp(10, 30).min(bottom - 1),
            false => screen.height - 2,
        };
        let inner = usize::from(width.saturating_sub(4));
        let Some(lines) = self.bar_lines(inner, usize::from(most.saturating_sub(2))) else {
            return;
        };
        let area = Rect {
            x: screen.x + (screen.width - width) / 2,
            y: screen.y + 1,
            width,
            height: most,
        };
        let theme = theme();
        // Everything behind the bar fades, so the bar is what stands out.
        let behind = Rect {
            height: bottom.saturating_sub(screen.y),
            ..screen
        };
        let faded = theme.dim.unwrap_or(theme.rule);
        let buffer = f.buffer_mut();
        for y in behind.top()..behind.bottom() {
            for x in behind.left()..behind.right() {
                let cell = &mut buffer[(x, y)];
                cell.set_fg(faded);
                cell.set_bg(ratatui::style::Color::Reset);
                cell.modifier = Modifier::empty();
            }
        }
        f.render_widget(ratatui::widgets::Clear, area);
        // Its own fill and rho's colour on its edge.
        let frame = Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(Style::new().fg(theme.accent))
            .style(Style::new().bg(theme.band))
            .padding(Padding::horizontal(1));
        let body = frame.inner(area);
        f.render_widget(frame, area);
        // Clicks on the task list land on its rows.
        for (rect, _) in &mut self.task_rows {
            rect.x = body.x;
            rect.y += body.y;
        }
        f.render_widget(ratatui::widgets::Paragraph::new(lines), body);
    }

    /// The completions as palette rows under their groups, each with the completion it is.
    pub(super) fn completion_lines(
        &self,
        completions: &[Completion],
        picked: usize,
        width: usize,
    ) -> Vec<(Option<usize>, Line<'static>)> {
        let typed = self.text();
        let typed = typed.split(' ').next().unwrap_or_default();
        let name_width = (width / 3).clamp(8, 32);
        let mut out = Vec::new();
        let mut group = "";
        for (i, completion) in completions.iter().enumerate() {
            if self.files.active() {
                let row = palette::Row {
                    name: path_label(&completion.label, width.saturating_sub(6)),
                    ..palette::Row::default()
                };
                out.push((
                    Some(i),
                    palette::line(&row, i == picked, width.saturating_sub(6), width),
                ));
                continue;
            }
            if completion.group != group {
                group = completion.group;
                out.push((
                    None,
                    Line::styled(
                        format!("   {}", group.to_uppercase()),
                        dim().add_modifier(Modifier::BOLD),
                    ),
                ));
            }
            // What is typed is the start of the name: those letters are underlined.
            let hits = match completion.label.starts_with(typed) && completion.group != "options" {
                true => (0..typed.chars().count() as u32).collect(),
                false => Vec::new(),
            };
            let row = palette::Row {
                name: completion.label.clone(),
                hits,
                rest: vec![Span::raw(completion.about.clone())],
                ..palette::Row::default()
            };
            out.push((Some(i), palette::line(&row, i == picked, name_width, width)));
        }
        out
    }

    /// The `/sessions` list: this directory's sessions, by title.
    pub(super) fn sessions_lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let selected = self.resume_pick.unwrap_or(0);
        let current = self.ready.as_ref().map(|ready| ready.session.id());
        let found = self.resume_found();
        let rows: Vec<palette::Row> = found
            .iter()
            .map(|(i, hits)| {
                let session = &self.sessions[*i];
                let mut facts = ago(session.updated);
                if current == Some(&session.id) {
                    facts.push_str(" · current");
                }
                palette::Row {
                    // Its title, or for a session never named, its id.
                    name: session
                        .label
                        .clone()
                        .unwrap_or_else(|| session.id.to_string()),
                    hits: hits.clone(),
                    facts,
                    ..palette::Row::default()
                }
            })
            .collect();
        let chosen = found.get(selected).map(|(i, _)| &self.sessions[*i]);
        let detail = chosen.map(|session| Line::styled(session.id.to_string(), dim()));
        palette::List {
            scope: "sessions",
            query: &self.resume_query,
            searches: true,
            reach: format!("{} of {} · this directory", rows.len(), self.sessions.len()),
            header: None,
            rows: &rows,
            selected,
            name_width: width.saturating_sub(30).max(width / 3).min(60),
            detail: detail.into_iter().collect(),
            keys: &[
                ("↑↓", "move"),
                ("Enter", "resume"),
                ("Ctrl-D", "delete"),
                ("Esc", "clear, then close"),
            ],
            empty: format!("No session matches \"{}\"", self.resume_query),
        }
        .lines(width, height)
    }

    fn draw_composer(&mut self, f: &mut Frame, content: Rect, band: Rect) {
        let block = Block::new()
            .style(user_message_style())
            .padding(Padding::vertical(u16::from(content.height >= 3)));
        let inner = block.inner(content);
        f.render_widget(block, band);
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
        // A command being typed shows in the command bar; here, where it went.
        if self.commanding() {
            f.render_widget(
                Line::styled("in the command bar above · Esc gives it back", dim()),
                Rect {
                    x: inner.x + gutter,
                    width,
                    height: 1,
                    ..inner
                },
            );
            return;
        }
        f.render_widget(
            &self.input,
            Rect {
                x: inner.x + gutter,
                width,
                ..inner
            },
        );
    }

    /// Include the whole live paragraph so it can be scrolled before it is committed.
    pub(super) fn transcript_preview(&self, width: usize) -> Vec<Line<'static>> {
        let mut lines = self.view.live_lines(width, usize::MAX);
        if self.view.verbosity == super::Verbosity::Normal {
            if !lines.is_empty() {
                lines.insert(0, Line::default());
            }
            return lines;
        }
        if lines.is_empty() {
            lines = self.view.running_lines(width);
            let activity = self.activity_line(width);
            if activity.spans.is_empty() {
                return lines;
            }
            lines.push(activity);
        }
        lines.insert(0, Line::default());
        lines
    }

    fn activity_line(&self, width: usize) -> Line<'static> {
        if !self.asks.is_empty() {
            return Line::default();
        }
        if self.armed {
            return Line::styled("Press Ctrl-C again to quit", warn());
        }
        let label = if self.opening_workspace() {
            "Opening workspace…".into()
        } else {
            match self.view.activity {
                Activity::Idle => return Line::default(),
                Activity::Thinking => "Thinking".into(),
                Activity::Generating => "Writing".into(),
                Activity::Running => match self.view.running_label() {
                    Some(label) => label,
                    None => return Line::default(),
                },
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
        if let Some(ready) = &self.ready {
            parts.push(
                match ready.sandbox.starts_with("sandbox") {
                    true => "sandbox",
                    false => "no sandbox",
                }
                .into(),
            );
            // OpenAI asks apps on the plan to say so.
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
        let hint = if self.resume_delete {
            ""
        } else if self.connect.is_some() || self.mcp_sign.is_some() {
            "Esc cancel"
        } else if self.transcript.selected.is_some() {
            "Enter open · c copy · @ attach · Alt-↑↓ next · Esc back"
        } else if self.strip.is_some() {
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
            "Ctrl-K everything · ↓ tasks · @ files · / commands"
        } else {
            "Ctrl-K everything · @ files · / commands"
        };
        let gap = (body.width as usize)
            .saturating_sub(Line::raw(&left).width() + Line::raw(hint).width());
        let replaced =
            gap == 0 && viewing.is_none() && (self.view.is_busy() || self.files.active());
        if replaced {
            left.clear();
            self.tasks_button = None;
        }
        if let Some(button) = &mut self.tasks_button {
            // Clipped to what is drawn.
            button.width = button.width.min(body.right().saturating_sub(button.x));
        }
        // The model bright, the rest grey; then the keys that matter now, each key bright.
        let mut spans = Vec::new();
        match left.split_once(" · ") {
            Some((model, rest)) if viewing.is_none() && !replaced => {
                spans.push(Span::styled(
                    model.to_owned(),
                    Style::new().fg(theme().bright),
                ));
                spans.push(Span::styled(format!(" · {rest}"), dim()));
            }
            _ => spans.push(Span::styled(left.clone(), dim())),
        }
        if gap > 0 || replaced {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.extend(hint_spans(hint));
        }
        f.render_widget(Line::from(spans), body);
        if let Some((mut area, text, style)) = warn.filter(|_| !replaced) {
            area.width = area.width.min(body.right().saturating_sub(area.x));
            f.render_widget(Line::styled(text, style), area);
        }
    }
}

/// A key hint, `↑↓ select · Tab complete`, with each key bright and what it does grey.
pub(super) fn hint_spans(hint: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (i, part) in hint.split(" · ").enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", dim()));
        }
        let at = if part.starts_with("← →") {
            "← →".len()
        } else {
            part.find(' ').unwrap_or(part.len())
        };
        spans.push(Span::styled(
            part[..at].to_owned(),
            Style::new().fg(theme().bright),
        ));
        spans.push(Span::styled(part[at..].to_owned(), dim()));
    }
    spans
}

/// `/connect`'s choices, in the command bar: the providers, then how to reach the one chosen.
fn connect_list(
    dialog: &crate::connect::Dialog,
    current: &crate::provider::Connection,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    use crate::connect::{Dialog, METHODS};
    let theme = theme();
    let now = current.label();
    let (scope, rows, selected, detail, keys): (_, Vec<palette::Row>, _, _, &[(&str, &str)]) =
        match dialog {
            Dialog::OpenAi(selected) => {
                let set = std::env::var("OPENAI_API_KEY").is_ok_and(|k| !k.is_empty());
                let rows = METHODS
                    .iter()
                    .enumerate()
                    .map(|(i, (name, about))| {
                        let current = match i {
                            0 => now == "ChatGPT plan",
                            1 => now.contains("saved key"),
                            _ => now.contains("environment"),
                        };
                        palette::Row {
                            mark: current.then(|| Span::styled("●", Style::new().fg(theme.ok))),
                            name: (*name).to_owned(),
                            rest: vec![Span::raw((*about).to_owned())],
                            facts: match (current, i, set) {
                                (true, _, _) => "now".into(),
                                (false, 2, false) => "not set".into(),
                                _ => String::new(),
                            },
                            ..palette::Row::default()
                        }
                    })
                    .collect();
                let detail = match selected {
                    0 => "Signs in in your browser; the session goes on with the new connection.",
                    1 => "Next: paste the key. rho keeps it in ~/.config/rho, owner-only.",
                    _ => "Uses OPENAI_API_KEY from rho's environment; nothing is saved.",
                };
                (
                    "connect › OpenAI",
                    rows,
                    *selected,
                    detail,
                    &[
                        ("↑↓", "move"),
                        ("Enter", "connect"),
                        ("←", "providers"),
                        ("Esc", "close"),
                    ][..],
                )
            }
            _ => (
                "connect",
                vec![palette::Row {
                    name: "OpenAI".into(),
                    rest: vec![Span::raw("models from your ChatGPT plan or an API key")],
                    facts: now.to_owned(),
                    ..palette::Row::default()
                }],
                0,
                "The provider rho sends requests to; only OpenAI so far.",
                &[("↑↓", "move"), ("Enter", "choose"), ("Esc", "close")][..],
            ),
        };
    palette::List {
        scope,
        query: "",
        searches: false,
        reach: format!("now: {now}"),
        header: None,
        rows: &rows,
        selected,
        name_width: 16,
        detail: vec![Line::styled(detail, dim())],
        keys,
        empty: String::new(),
    }
    .lines(width, height)
}

/// `/connect`'s last step, the key, as a block that waits for you.
fn key_block(key: &str, inner: usize) -> (super::block::Block, &'static str) {
    let theme = theme();
    let body = vec![
        Line::default(),
        Line::raw("Paste a key from platform.openai.com/api-keys. rho keeps it, owner-only."),
        Line::from(vec![
            Span::styled(
                "•".repeat(key.chars().count().min(inner.saturating_sub(2))),
                Style::new().fg(theme.bright),
            ),
            Span::styled(" ", Style::new().bg(theme.text)),
        ]),
        Line::styled("Blank keeps the key rho already has.", dim()),
    ];
    let block = super::block::Block::new(
        "connect",
        theme.accent,
        vec![
            Span::styled("OpenAI", Style::new().fg(theme.bright)),
            Span::styled("  ›  API key", dim()),
        ],
    )
    .fill(theme.waiting)
    .facts("? 3 of 3")
    .body(body);
    (block, "Enter save and connect · ← methods · Esc cancel")
}
