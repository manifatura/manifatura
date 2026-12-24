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
use super::row::Row;
use super::sidebar::meter;
use super::theme::{bright, error, info, ok, theme, warn};
use super::view::{
    PROMPT_PADDING, accent, clip, dim, prompt_marker, prompt_rows, prompt_text_width, tokens,
    user_message_style,
};
use super::{Activity, App, LOG_BUTTON, LOG_PANEL, PromptReadiness, SPINNER, ago};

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

/// The rows the parts of the dock want: the composer, the completions with the files hint, the agents strip and
/// the log.
struct DockRows {
    editor: u16,
    menu: usize,
    strip: usize,
    logs: usize,
}

/// A rule down column `x` of `area`'s rows, between two panes or a pane and the sidebar.
pub(super) fn vrule(f: &mut Frame, x: u16, area: Rect) {
    let rule = super::theme::fg(theme().rule);
    for y in area.top()..area.bottom() {
        f.render_widget(Span::styled("│", rule), Rect::new(x, y, 1, 1));
    }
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
        let editor_width = conversation_area(Rect::new(0, 0, width, height)).width;
        let menu = self
            .completion_lines(&self.dock_completions(), self.picked, editor_width.into())
            .len();
        let wants = self.dock_wants(editor_width, menu);
        let extras = wants.menu + wants.strip + wants.logs;
        // Leave a blank row between the transcript and the controls when space permits.
        (wants.editor + 2 + extras.min(usize::from(limit)) as u16).min(limit)
    }

    /// The rows each part of the dock wants, at `width` columns, with `menu` rows of completions: the parts are
    /// counted here only, for the dock's height and for drawing it.
    fn dock_wants(&self, width: u16, menu: usize) -> DockRows {
        DockRows {
            editor: self.editor_rows(width),
            menu: menu + usize::from(self.files.hint().is_some()),
            strip: self.strip_rows(),
            logs: match self.logs_open {
                true => 1 + self.log.len().clamp(1, LOG_PANEL),
                false => 0,
            },
        }
    }

    fn editor_rows(&self, width: u16) -> u16 {
        let columns = prompt_text_width(width.into());
        let mut rows = 0;
        for line in self.input.lines() {
            rows += prompt_rows(line, columns, 6 - rows).len();
            if rows >= 6 {
                break;
            }
        }
        rows as u16 + 2 * PROMPT_PADDING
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
        let footer_row = (rows.height >= 2).then(|| {
            rows.height -= 1;
            Rect {
                y: rows.bottom(),
                height: 1,
                ..rows
            }
        });
        let composer_band = rows;
        rows = conversation_area(rows);
        let width = rows.width as usize;
        // Budget the editor first. Suggestions and logs only use spare rows.
        let reserved = if self.files.active() && rows.height >= 4 {
            2
        } else {
            0
        };
        let completions = self.dock_completions();
        let hint = self.files.hint();
        let picked = self.picked.min(completions.len().saturating_sub(1));
        let menu_lines = self.completion_lines(&completions, picked, width);
        let wants = self.dock_wants(rows.width, menu_lines.len());
        let editor = wants.editor.min(rows.height.saturating_sub(reserved));
        let mut spare = rows.height - editor;
        let mut fit = |want: usize| {
            let got = want.min(usize::from(spare)) as u16;
            spare -= got;
            got
        };
        let menu = fit(wants.menu);
        // The agents strip, right over the composer, while there are subagents.
        let strip = fit(wants.strip);
        let logs = fit(wants.logs);
        take(&mut rows, spare);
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
        let first = palette::first_shown(at, room);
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

    /// A pending sign-in or key entry, shown by the composer.
    pub(super) fn action_lines(&self, width: usize) -> Option<Vec<Line<'static>>> {
        let theme = theme();
        let inner = super::block::inner(width);
        let (block, keys) = if let Some(super::Modal::Connect(
            dialog @ (crate::connect::Dialog::Key { .. }
            | crate::connect::Dialog::Url(_)
            | crate::connect::Dialog::VertexTarget(_)
            | crate::connect::Dialog::ServerKey { .. }),
        )) = &self.modal
        {
            input_block(dialog, inner)
        } else if let Some(sign) = &self.mcp_sign {
            let mut body = vec![
                Line::default(),
                Line::raw(
                    "Opened the sign-in in your browser. On another machine, open this there:",
                ),
                Line::styled(clip(&sign.url, inner), info()),
                Line::default(),
                Line::raw("then paste the address the browser ends on:"),
                Line::from(vec![
                    Span::styled(clip(&sign.address, inner.saturating_sub(2)), bright()),
                    Span::styled(" ", super::theme::cursor()),
                ]),
            ];
            if let Some(problem) = &sign.problem {
                body.push(Line::styled(clip(problem, inner), error()));
            }
            let block = super::block::Block::new(
                "sign in",
                theme.accent,
                vec![
                    Span::styled(sign.name.clone(), bright()),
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
        use super::Modal;
        match &self.modal {
            Some(Modal::Connect(
                crate::connect::Dialog::Key { .. }
                | crate::connect::Dialog::Url(_)
                | crate::connect::Dialog::VertexTarget(_)
                | crate::connect::Dialog::ServerKey { .. },
            )) => {}
            Some(Modal::Connect(dialog)) => {
                let ready = self.ready.as_ref()?;
                return Some(connect_list(dialog, &ready.connections, width, height));
            }
            Some(Modal::Confirm(confirm)) => return Some(confirm.lines(width, height)),
            Some(Modal::Sessions(_)) => return Some(self.sessions_lines(width, height)),
            Some(Modal::Rename(_)) => {
                let mut lines = vec![
                    Line::styled("Rename session", bright()),
                    Line::styled("› ", info()),
                ];
                if height > 2 {
                    lines.resize(height - 1, Line::default());
                    lines.push(Line::from(hint_spans("Enter save · Esc cancel")));
                }
                return Some(lines);
            }
            Some(Modal::Rewind(rewind)) => return Some(rewind.lines(w, h)),
            Some(Modal::Fork(pick)) => return Some(pick.lines(w, h)),
            Some(Modal::Tasks(_)) => return Some(self.tasks_lines(width, height)),
            Some(Modal::Skills(pick)) => return Some(pick.lines(w, h)),
            Some(Modal::Listing(listing)) => return Some(listing.lines(w, h)),
            Some(Modal::Mcp(pick)) => {
                let ready = self.ready.as_ref()?;
                return Some(pick.lines(&ready.servers, w, h));
            }
            Some(Modal::Models(pick)) => return Some(pick.lines(w, h)),
            None => {}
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
            && self.browsing.is_none()
            && !self.completions_hidden
            && matches!(self.input.lines(), [line] if line.starts_with('/'))
    }

    /// The commands matching what is typed after `/`, under the line as typed.
    fn commands_lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let completions = self.completions();
        let picked = self.picked.min(completions.len().saturating_sub(1));
        let mut out = vec![Line::from(vec![
            Span::styled(" › ", accent()),
            Span::styled(self.text(), bright()),
            Span::styled(" ", super::theme::cursor()),
        ])];
        out.push(Line::default());
        if completions.is_empty() {
            out.push(Line::styled("   No matching suggestions", dim()));
        }
        let menu = self.completion_lines(&completions, picked, width);
        let room = height.saturating_sub(4).max(1);
        let at = menu
            .iter()
            .position(|(i, _)| *i == Some(picked))
            .unwrap_or(0);
        let first = palette::first_shown(at, room);
        out.extend(menu.into_iter().skip(first).take(room).map(|(_, l)| l));
        // Filled to the bar's height, the keys at its bottom.
        let pad = height.saturating_sub(out.len() + 1);
        out.extend(std::iter::repeat_n(Line::default(), pad));
        let hint = if completions.is_empty() {
            "Esc close"
        } else {
            "↑↓ move · Tab complete · Enter run · Esc close"
        };
        out.push(Line::from(
            [Span::raw("   ")]
                .into_iter()
                .chain(hint_spans(hint))
                .collect::<Vec<_>>(),
        ));
        out
    }

    /// The command bar, at the top over the conversation, framed: whatever list is open.
    pub(super) fn draw_bar(&mut self, f: &mut Frame, screen: Rect, bottom: u16) {
        self.task_rows.clear();
        self.bar_area = Rect::default();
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
        self.panes_mut()
            .for_each(super::screen::Transcript::hide_mouse_target);
        let area = Rect {
            x: screen.x + (screen.width - width) / 2,
            y: screen.y + 1,
            width,
            height: most,
        };
        let theme = theme();
        self.bar_area = area;
        // Everything behind the bar fades, so the bar is what stands out.
        let behind = Rect {
            height: bottom.saturating_sub(screen.y),
            ..screen
        };
        let faded = theme.dim;
        let buffer = f.buffer_mut();
        for y in behind.top()..behind.bottom() {
            for x in behind.left()..behind.right() {
                let cell = &mut buffer[(x, y)];
                cell.set_fg(faded);
                cell.set_bg(theme.answer);
                cell.modifier = Modifier::empty();
            }
        }
        f.render_widget(ratatui::widgets::Clear, area);
        // rho's colour on its edge, and the screen's fill: a fill of its own would show outside the line, which runs
        // through the middle of its cells.
        let frame = Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(Style::new().fg(theme.accent))
            .style(theme.base())
            .padding(Padding::horizontal(1));
        let body = frame.inner(area);
        f.render_widget(frame, area);
        // Clicks on the task list land on its rows.
        for (rect, _) in &mut self.task_rows {
            rect.x = body.x;
            rect.y += body.y;
        }
        f.render_widget(ratatui::widgets::Paragraph::new(lines), body);
        if let Some(super::Modal::Rename(input)) = &self.modal
            && body.height >= 2
        {
            f.render_widget(
                input.as_ref(),
                Rect::new(body.x + 2, body.y + 1, body.width.saturating_sub(2), 1),
            );
        }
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
        let selected = self.session_pick().map_or(0, |pick| pick.search.selected);
        let query = self
            .session_pick()
            .map_or("", |pick| pick.search.query.as_str());
        let current = self.ready.as_ref().map(|ready| &ready.id);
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
            query,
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
            empty: format!("No session matches \"{query}\""),
        }
        .lines(width, height)
    }

    fn draw_composer(&mut self, f: &mut Frame, content: Rect, band: Rect) {
        let block = Block::new()
            .style(user_message_style())
            .padding(Padding::vertical(
                PROMPT_PADDING.min(content.height.saturating_sub(1) / 2),
            ));
        let inner = block.inner(content);
        f.render_widget(block, band);
        let gutter = inner.width.min(super::block::INSET as u16);
        f.render_widget(prompt_marker(), inner);
        let width = (prompt_text_width(inner.width.into()) as u16).min(inner.width - gutter);
        if width == 0 {
            return;
        }
        let placeholder = match self.viewing().and_then(|i| self.children.get(i)) {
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
        // Set at each draw, since the theme may have changed.
        self.input.set_placeholder_style(dim());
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
    pub(super) fn transcript_preview(
        previous: &[super::Item],
        view: &super::View,
        width: usize,
        activity: Line<'static>,
        tick: usize,
    ) -> Vec<Row> {
        let mut lines = view.live_rows(width, usize::MAX);
        if lines.is_empty() {
            lines.extend(view.running_lines(width, tick));
        }
        if !activity.spans.is_empty() {
            // A row apart from the reply or the calls above it, as it stands apart from the conversation while
            // thinking.
            if !lines.is_empty() {
                lines.push(Row::default());
            }
            lines.push(activity.into());
        }
        if !lines.is_empty() && !view.continues_reply() {
            lines.insert(0, Row::default());
            if view.starts_reply() && super::view::reply_gap(previous) {
                lines.insert(0, Row::default());
            }
        }
        lines
    }

    pub(super) fn activity_line(
        &self,
        view: &super::View,
        width: usize,
        focused: bool,
    ) -> Line<'static> {
        if focused && !self.asks.is_empty() {
            return Line::default();
        }
        if focused && self.armed {
            return Line::styled("Press Ctrl-C again to quit", warn());
        }
        let label = if focused && self.rewinding.is_some() {
            "Rewinding…".into()
        } else if focused && let PromptReadiness::Waiting(reason) = self.prompt_readiness() {
            let prefix = if self.pending_message.is_some() {
                "Queued · "
            } else {
                ""
            };
            format!("{prefix}{}…", reason.description())
        } else {
            match view.activity {
                Activity::Idle => return Line::default(),
                Activity::Thinking => "Thinking".into(),
                Activity::Generating => "Writing".into(),
                // What runs shows above it.
                Activity::Running => "Working".into(),
            }
        };
        let mut facts = Vec::new();
        if let Some(since) = view.since {
            facts.push(super::tasks::duration(since.elapsed().as_secs()));
        }
        if view.written() > 0 {
            facts.push(format!("↓ {} tokens", super::view::tokens(view.written())));
        }
        // Esc first lets go of what else it holds.
        let stops =
            self.viewing().is_none() && self.transcript.selected.is_none() && self.strip.is_none();
        if focused && view.is_busy() && stops {
            facts.push("Esc stops".into());
        }
        // The facts that fit after the label, the time first.
        let mut tail = String::new();
        for fact in facts {
            let more = format!("{tail} · {fact}");
            if 2 + Line::raw(&label).width() + Line::raw(&more).width() > width && !tail.is_empty()
            {
                break;
            }
            tail = more;
        }
        Line::from(vec![
            Span::styled(format!("{} ", SPINNER[self.tick % SPINNER.len()]), accent()),
            Span::raw(clip(
                &label,
                width.saturating_sub(2 + Line::raw(&tail).width()),
            )),
            Span::styled(tail, dim()),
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
        let viewing = self.viewing().and_then(|i| self.children.get(i));
        // Auto mode, first and in the warning colour: it asks less, so it should never go unseen.
        let auto = self.ready.as_ref().is_some_and(|ready| ready.auto.on());
        // The badge, then a space.
        let badge_width = if auto { AUTO_BADGE.len() as u16 + 1 } else { 0 };
        let mut parts: Vec<(Part, String)> = Vec::new();
        if !self.model.is_empty() {
            parts.push((Part::Model, self.model.clone()));
            parts.push((Part::Effort, format!("{} effort", self.effort_label())));
        }
        // The context as a meter, coloured as it fills: from 80% and from 95%.
        let mut fill = None;
        let mut compact_context = None;
        match self.context {
            Some((used, Some(window))) => {
                let (bar, style) = meter(used, window, 8);
                let counts = format!("{}/{}", tokens(used), tokens(window.into()));
                parts.push((Part::Context, format!("{bar} {counts}")));
                compact_context = Some(counts);
                fill = Some(style);
            }
            Some((used, None)) => parts.push((Part::Context, format!("{} context", tokens(used)))),
            None => {}
        }
        // What the session and its subagents spent.
        if let Some(spent) = self
            .ready
            .as_ref()
            .and_then(|ready| crate::pricing::global().spend(&ready.id).label())
        {
            parts.push((Part::Cost, spent));
        }
        let running = self.running_tasks();
        if running > 0 {
            parts.push((Part::Tasks, format!("{running} in background")));
        }
        if !self.place.is_empty() {
            parts.push((Part::Place, self.place.clone()));
        }
        // A subagent shown: where you are, and how to get back.
        if let Some(child) = viewing {
            parts.clear();
            if let Some(model) = &child.status.model {
                parts.push((Part::Model, model.clone()));
            }
            parts.extend([
                (Part::Other, "‹ main".into()),
                (Part::Other, format!("{} subagent", child.agent)),
                (Part::Other, child.state()),
            ]);
        }
        let tasks = (running > 0 && viewing.is_none()) || !self.children.is_empty();
        let feedback = self.toast.as_ref().filter(|_| self.asks.is_empty());
        let hint = match feedback {
            Some(toast) => toast.text.as_str(),
            None => self.footer_hint(viewing.is_some(), tasks),
        };
        // What does not fit beside the hint goes, least needed first: the folder shortened, then gone, then the
        // spend, then the effort, then the context.
        let room = (body.width.saturating_sub(badge_width) as usize)
            .saturating_sub(Line::raw(hint).width() + 1);
        let joined = |parts: &[(Part, String)]| {
            parts
                .iter()
                .map(|(_, p)| p.as_str())
                .collect::<Vec<_>>()
                .join(" · ")
        };
        let width = |parts: &[(Part, String)]| Line::raw(joined(parts).as_str()).width();
        if let Some(i) = parts.iter().position(|(part, _)| *part == Part::Place)
            && width(&parts) > room
        {
            let others = width(&parts) - Line::raw(parts[i].1.as_str()).width();
            match shorten_place(&self.place, room.saturating_sub(others)) {
                Some(place) => parts[i].1 = place,
                None => {
                    parts.remove(i);
                }
            }
        }
        if let Some(counts) = compact_context
            && width(&parts) > room
            && let Some((_, text)) = parts.iter_mut().find(|(part, _)| *part == Part::Context)
        {
            *text = counts;
        }
        for drop in [Part::Cost, Part::Effort, Part::Context] {
            if width(&parts) > room {
                parts.retain(|(part, _)| *part != drop);
            }
        }
        let mut left = joined(&parts);
        let at = |parts: &[(Part, String)], at: usize| {
            let before = parts[..at]
                .iter()
                .map(|(_, p)| Line::raw(p.as_str()).width() + 3)
                .sum::<usize>();
            Rect {
                x: body.x + badge_width + before as u16,
                width: Line::raw(parts[at].1.as_str()).width() as u16,
                ..body
            }
        };
        let fill = fill.filter(|_| viewing.is_none()).and_then(|style| {
            let i = parts.iter().position(|(part, _)| *part == Part::Context)?;
            Some((at(&parts, i), parts[i].1.clone(), style))
        });
        // The tasks label answers clicks.
        self.tasks_button = parts
            .iter()
            .position(|(part, _)| *part == Part::Tasks)
            .filter(|_| viewing.is_none())
            .map(|i| at(&parts, i));
        let gap = (body.width.saturating_sub(badge_width) as usize)
            .saturating_sub(Line::raw(&left).width() + Line::raw(hint).width());
        let replaced = gap == 0
            && (feedback.is_some()
                || viewing.is_none() && (self.view.is_busy() || self.files.active()));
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
        if auto {
            spans.push(Span::styled(
                AUTO_BADGE,
                warn().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            ));
            spans.push(Span::raw(" "));
        }
        match left.split_once(" · ") {
            Some((model, rest)) if viewing.is_none() && !replaced => {
                spans.push(Span::styled(model.to_owned(), bright()));
                spans.push(Span::styled(format!(" · {rest}"), dim()));
            }
            _ => spans.push(Span::styled(left.clone(), dim())),
        }
        if gap > 0 || replaced {
            spans.push(Span::raw(" ".repeat(gap)));
            if feedback.is_some() {
                spans.push(Span::styled(hint, accent()));
            } else {
                spans.extend(hint_spans(hint));
            }
        }
        f.render_widget(Line::from(spans), body);
        if let Some((mut area, text, style)) = fill.filter(|_| !replaced) {
            area.width = area.width.min(body.right().saturating_sub(area.x));
            f.render_widget(Line::styled(text, style), area);
        }
    }

    /// The keys that matter now, for the footer's right.
    fn footer_hint(&self, viewing: bool, tasks: bool) -> &'static str {
        if matches!(self.modal, Some(super::Modal::Confirm(_))) {
            ""
        } else if matches!(self.modal, Some(super::Modal::Connect(_))) || self.mcp_sign.is_some() {
            "Esc cancel"
        } else if self.transcript.selected.is_some() {
            "Enter open · c copy · @ attach · Alt-↑↓ next · Esc back"
        } else if self.strip.is_some() {
            "↑↓ select · Enter show · t tasks · Esc back"
        } else if viewing {
            "← → agents · ↓ list · Esc back to main"
        } else if self.files.active() {
            "↑↓ select · Tab/Enter insert · Esc close"
        } else if self.view.is_busy() {
            // The status row says that Esc stops it.
            "Enter steer"
        } else if !self.completions().is_empty() {
            "↑↓ select · Tab complete · Esc close"
        } else if self.has_agents() {
            "← → agents · ↓ list · / commands"
        } else if tasks {
            "Ctrl-K everything · ↓ tasks · @ files · / commands"
        } else {
            "Ctrl-K everything · @ files · / commands"
        }
    }
}

/// The footer's first mark while auto mode is on.
const AUTO_BADGE: &str = " AUTO ";

/// A footer part, for what goes first when the footer is short.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Model,
    Effort,
    Context,
    Cost,
    Tasks,
    Place,
    Other,
}

/// `place` in at most `width`: whole, else its last folders after `…/`, else its last folder alone; `None` when
/// not even that fits.
fn shorten_place(place: &str, width: usize) -> Option<String> {
    let fits = |text: &str| Line::raw(text).width() <= width;
    if fits(place) {
        return Some(place.to_owned());
    }
    let folders: Vec<&str> = place.split('/').filter(|f| !f.is_empty()).collect();
    for from in 1..folders.len() {
        let tail = format!("…/{}", folders[from..].join("/"));
        if fits(&tail) {
            return Some(tail);
        }
    }
    folders
        .last()
        .map(|last| last.to_string())
        .filter(|last| fits(last))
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
        spans.push(Span::styled(part[..at].to_owned(), bright()));
        spans.push(Span::styled(part[at..].to_owned(), dim()));
    }
    spans
}

/// `/connect`'s choices, in the command bar: the providers, each with how it is connected, then the ways to reach
/// the one chosen.
fn connect_list(
    dialog: &crate::connect::Dialog,
    now: &crate::provider::Connections,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    use crate::connect::{Dialog, Way, ways};
    use crate::provider::{Connection, Kind};
    let (scope, rows, selected, detail, keys): (_, Vec<palette::Row>, _, String, &[(&str, &str)]) =
        match dialog {
            Dialog::Ways { kind, at } => {
                let current = now.get(*kind);
                let rows = ways(*kind, current.is_some())
                    .into_iter()
                    .map(|(way, name, about)| {
                        let on = match (way, current) {
                            (Way::ChatGpt, Some(Connection::ChatGpt(_))) => true,
                            (Way::Key, Some(Connection::Key { environment, .. })) => !environment,
                            (Way::Environment, Some(Connection::Key { environment, .. })) => {
                                *environment
                            }
                            (Way::Server, Some(Connection::Server(_))) => true,
                            (Way::Adc, Some(Connection::Adc { .. })) => true,
                            _ => false,
                        };
                        let unset = way == Way::Environment
                            && kind.env().is_some_and(|var| {
                                std::env::var(var).map_or(true, |k| k.trim().is_empty())
                            });
                        palette::Row {
                            mark: on.then(|| Span::styled("●", ok())),
                            name,
                            rest: vec![Span::raw(about)],
                            facts: match (on, unset) {
                                (true, _) => "now".into(),
                                (false, true) => "not set".into(),
                                _ => String::new(),
                            },
                            ..palette::Row::default()
                        }
                    })
                    .collect();
                let detail = match ways(*kind, current.is_some()).get(*at).map(|w| w.0) {
                    Some(Way::ChatGpt) => {
                        "Signs in in your browser; the session goes on with the new connection."
                            .into()
                    }
                    Some(Way::Key) => {
                        "Next: paste the key. rho keeps it in ~/.config/rho, owner-only.".into()
                    }
                    Some(Way::Environment) => format!(
                        "Uses {} from rho's environment; nothing is saved.",
                        kind.env().unwrap_or_default()
                    ),
                    Some(Way::Server) => "Next: its URL, then its key if it takes one.".into(),
                    Some(Way::Adc) => "Next: Google Cloud project/location.".into(),
                    _ => "Its models leave /models; the others stay connected.".into(),
                };
                (
                    "connect › provider",
                    rows,
                    *at,
                    detail,
                    &[
                        ("↑↓", "move"),
                        ("Enter", "choose"),
                        ("←", "providers"),
                        ("Esc", "close"),
                    ][..],
                )
            }
            Dialog::Providers(at) => {
                let rows = Kind::ALL
                    .into_iter()
                    .map(|kind| {
                        let connection = now.get(kind);
                        let about = match kind {
                            Kind::OpenAi => "your ChatGPT plan or an API key",
                            Kind::Anthropic => "Claude, with an API key",
                            Kind::Vertex => "Gemini, with a Cloud API key or ADC",
                            Kind::Gemini => "Gemini Developer API with an AI Studio key",
                            Kind::OpenRouter => "models from many providers, with one key",
                            Kind::Server => {
                                "llama.cpp, vLLM, or any server that speaks Chat Completions"
                            }
                        };
                        palette::Row {
                            mark: connection.is_some().then(|| Span::styled("●", ok())),
                            name: kind.title().to_owned(),
                            rest: vec![Span::raw(about)],
                            facts: connection.map(Connection::how).unwrap_or_default(),
                            ..palette::Row::default()
                        }
                    })
                    .collect();
                (
                    "connect",
                    rows,
                    *at,
                    "Connected providers' models are all in /models, as provider/model.".to_owned(),
                    &[("↑↓", "move"), ("Enter", "choose"), ("Esc", "close")][..],
                )
            }
            _ => return Vec::new(),
        };
    let connected = now.iter().count();
    palette::List {
        scope,
        query: "",
        searches: false,
        reach: format!("{connected} connected"),
        header: None,
        rows: &rows,
        selected,
        name_width: 26,
        detail: vec![Line::styled(detail, dim())],
        keys,
        empty: String::new(),
    }
    .lines(width, height)
}

/// `/connect`'s typed steps, a key, a server's URL and the key it takes, as a block that waits for you.
fn input_block(
    dialog: &crate::connect::Dialog,
    inner: usize,
) -> (super::block::Block, &'static str) {
    use crate::connect::Dialog;
    let theme = theme();
    let masked = |text: &str| "•".repeat(text.chars().count().min(inner.saturating_sub(2)));
    let (title, step, about, shown, note, keys) = match dialog {
        Dialog::Key { kind, key } => (
            kind.title().to_owned(),
            "API key",
            format!(
                "Paste a key from {}. rho keeps it, owner-only.",
                kind.keys_at()
            ),
            masked(key),
            "",
            "Enter save and connect · ← ways · Esc cancel",
        ),
        Dialog::VertexTarget(target) => (
            "Google Vertex AI".into(),
            "ADC",
            "Enter project/location, for example my-project/global.".into(),
            target.clone(),
            "Without a location, rho uses global.",
            "Enter save and connect · ← ways · Esc cancel",
        ),
        Dialog::Url(url) => (
            "OpenAI-compatible server".to_owned(),
            "URL",
            "Its base URL, the one /models and /chat/completions are under.".to_owned(),
            url.clone(),
            "llama-server listens at http://localhost:8080/v1 unless told otherwise.",
            "Enter next · ← providers · Esc cancel",
        ),
        Dialog::ServerKey { url, key } => (
            url.clone(),
            "key",
            "Its API key, if it takes one.".to_owned(),
            masked(key),
            "Enter without one connects as it is.",
            "Enter connect · ← URL · Esc cancel",
        ),
        _ => (String::new(), "", String::new(), String::new(), "", ""),
    };
    let body = vec![
        Line::default(),
        Line::raw(about),
        Line::from(vec![
            Span::styled(shown, bright()),
            Span::styled(" ", super::theme::cursor()),
        ]),
        Line::styled(note, dim()),
    ];
    let block = super::block::Block::new(
        "connect",
        theme.accent,
        vec![
            Span::styled(title, bright()),
            Span::styled(format!("  ›  {step}"), dim()),
        ],
    )
    .fill(theme.waiting)
    .body(body);
    (block, keys)
}
