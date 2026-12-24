//! Scrollable transcript on the alternate screen.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use super::layout::conversation_area;
use super::row::{self, Row};
use super::{App, Item, View};

/// From how many columns a subagent shows beside the session instead of in its place.
const SIDE_BY_SIDE: u16 = 160;

/// How soon presses in the same row count as one double or triple click.
const CLICKS: std::time::Duration = std::time::Duration::from_millis(400);

/// A selection being dragged, from where the button went down to where the pointer is. Its ends are a row of the
/// transcript (with its live part after it) and a column of the pane, so it holds while the pane scrolls.
#[derive(Clone, Copy)]
struct Drag {
    anchor: (usize, usize),
    end: (usize, usize),
    moved: bool,
    block: Option<usize>,
    /// The first row shown when it started, and whether the pane was following the latest output then.
    top: usize,
    followed: bool,
}

impl Drag {
    /// The columns of row `row` it selects, of the row's `text` only: from its start on its first row, to its end
    /// on its last, all of the text on the rows between.
    fn columns(&self, row: usize, text: std::ops::Range<usize>) -> std::ops::Range<usize> {
        let (first, last) = (self.anchor.min(self.end), self.anchor.max(self.end));
        if !self.moved || row < first.0 || row > last.0 {
            return 0..0;
        }
        let start = match row == first.0 {
            true => first.1.max(text.start),
            false => text.start,
        };
        let end = match row == last.0 {
            true => (last.1 + 1).min(text.end),
            false => text.end,
        };
        start..end.max(start)
    }
}

#[derive(Default)]
pub(super) struct Transcript {
    items: Vec<Item>,
    /// For each item, the first item of its selectable block, if any.
    block_owners: Vec<Option<usize>>,
    /// Cached rows include colours as well as wrapping.
    palette: Option<super::theme::Theme>,
    starts: Vec<usize>,
    rows: Vec<Row>,
    width: usize,
    /// None follows the latest output; otherwise anchor the first visible row.
    top: Option<usize>,
    bottom: usize,
    area: Rect,
    /// The rows on the screen, and the live rows after the transcript's as last drawn.
    visible: Vec<Row>,
    live: Vec<Row>,
    drag: Option<Drag>,
    /// The latest press: when, in which row, and how many came one after another there.
    clicks: Option<(std::time::Instant, usize, u8)>,
    /// The block Alt-↑↓ selected, and the blocks opened in place.
    pub(super) selected: Option<usize>,
    opened: std::collections::BTreeSet<usize>,
}

impl Transcript {
    fn update(&mut self, view: &mut View, width: usize) {
        // What you are selecting holds still: what arrives meanwhile waits in the view until you let go.
        if self.drag.is_some() {
            return;
        }
        if view.take_cleared() {
            *self = Self::default();
        }
        for item in view.take_committed() {
            if self
                .items
                .last_mut()
                .is_some_and(|last| last.merge_exploration(&item))
            {
                self.redraw(self.items.len() - 1);
                continue;
            }
            if let Some(id) = item.command_id()
                && let Some(at) = self.items.iter().rposition(|i| i.command_id() == Some(id))
            {
                self.items[at] = item;
                if at < self.starts.len() {
                    self.redraw(at);
                    // A completed command may join the next group of summaries.
                    self.redraw(at + 1);
                }
                continue;
            }
            // A turn keeps one plan block: a later plan replaces it where it is.
            if item.is_plan() {
                let turn = self
                    .items
                    .iter()
                    .rposition(|i| matches!(i, Item::User(_)))
                    .map_or(0, |i| i + 1);
                if let Some(at) = (turn..self.items.len())
                    .rev()
                    .find(|&i| self.items[i].is_plan())
                {
                    self.items[at] = item;
                    if at < self.starts.len() && self.width > 0 {
                        self.redraw(at);
                    }
                    continue;
                }
            }
            let owner = match &item {
                Item::Answer { opens: false, .. } => self
                    .items
                    .iter()
                    .rposition(|item| matches!(item, Item::Answer { opens: true, .. }))
                    .and_then(|i| self.block_owners[i]),
                _ => item.selectable().then_some(self.items.len()),
            };
            self.block_owners.push(owner);
            self.items.push(item);
        }
        let mut anchor = None;
        let palette = super::theme::theme();
        if self.width != width || self.palette != Some(palette) {
            self.palette = Some(palette);
            if let Some(top) = self.top {
                let item = self
                    .starts
                    .partition_point(|&start| start <= top)
                    .saturating_sub(1);
                anchor = Some(if top < self.rows.len() {
                    (item, top - self.starts[item])
                } else {
                    (self.starts.len(), top - self.rows.len())
                });
            }
            self.width = width;
            self.rows.clear();
            self.starts.clear();
        }
        for i in self.starts.len()..self.items.len() {
            self.starts.push(self.rows.len());
            let rows = self.render(i, width);
            self.rows.extend(rows);
        }
        if let Some((item, offset)) = anchor {
            let start = self.starts.get(item).copied().unwrap_or(self.rows.len());
            self.top = Some(if item < self.items.len() {
                let end = self
                    .starts
                    .get(item + 1)
                    .copied()
                    .unwrap_or(self.rows.len());
                (start + offset).min(end.saturating_sub(1))
            } else {
                start + offset
            });
        }
    }

    /// Item `i`'s rows: opened or not, and lit when it is the one selected.
    fn render(&self, i: usize, width: usize) -> Vec<Row> {
        let item = &self.items[i];
        let mut rows = match self.opened.contains(&i) {
            true => item.open_rows(width),
            false if item.summary() && i > 0 && self.opened.contains(&(i - 1)) => item.rows(width),
            false => item.rows_after(&self.items[..i], width),
        };
        if self.selected.is_some()
            && self.selected == self.block_owners[i]
            && (!item.is_patch() || rows.iter().any(|row| row.fold))
        {
            let theme = super::theme::theme();
            for row in &mut rows {
                super::block::highlight(&mut row.line, theme);
            }
        }
        rows
    }

    /// The opener and its continuation chunks. Notices can appear between chunks.
    fn block_items(&self, owner: usize) -> impl Iterator<Item = usize> + '_ {
        let answer = matches!(self.items[owner], Item::Answer { .. });
        std::iter::once(owner).chain(
            (owner + 1..self.starts.len())
                .take_while(move |&i| {
                    answer && !matches!(self.items[i], Item::Answer { opens: true, .. })
                })
                .filter(move |&i| self.block_owners[i] == Some(owner)),
        )
    }

    fn redraw_block(&mut self, owner: usize) {
        let items: Vec<_> = self.block_items(owner).collect();
        for i in items {
            self.redraw(i);
        }
    }

    /// Draws item `i` again, after it was selected, opened or closed.
    fn redraw(&mut self, i: usize) {
        let Some(&start) = self.starts.get(i) else {
            return;
        };
        let end = self.starts.get(i + 1).copied().unwrap_or(self.rows.len());
        let rows = self.render(i, self.width);
        let new_end = start + rows.len();
        let grown = rows.len() as isize - (end - start) as isize;
        self.rows.splice(start..end, rows);
        for later in &mut self.starts[i + 1..] {
            *later = later.saturating_add_signed(grown);
        }
        // Keep what a scrolled reader sees in place: rows above it moved by the change, and rows that are gone
        // leave the reader at the block.
        if let Some(top) = self.top {
            if end <= top {
                self.top = Some(top.saturating_add_signed(grown));
            } else if start < top && top >= new_end {
                self.top = Some(start);
            }
        }
    }

    /// Moves the selection to the previous (`-1`) or next block, from the latest when none is; past the latest it
    /// goes back to the composer. The block comes into view.
    pub(super) fn select(&mut self, step: isize) {
        let blocks: Vec<usize> = (0..self.starts.len())
            .filter(|&i| self.block_owners[i] == Some(i))
            .collect();
        let at = self
            .selected
            .and_then(|s| blocks.iter().position(|&b| b == s));
        let next = match (at, step < 0) {
            (None, true) => blocks.last().copied(),
            (None, false) => None,
            (Some(at), true) => blocks.get(at.saturating_sub(1)).copied(),
            (Some(at), false) => blocks.get(at + 1).copied(),
        };
        let before = std::mem::replace(&mut self.selected, next);
        if let Some(before) = before {
            self.redraw_block(before);
        }
        if let Some(next) = next {
            self.redraw_block(next);
            self.reveal(next);
        }
    }

    /// Scrolls so item `i` is on screen.
    fn reveal(&mut self, i: usize) {
        let height = usize::from(self.area.height).max(1);
        let start = self.starts[i];
        let last = self.block_items(i).last().unwrap_or(i);
        let end = self
            .starts
            .get(last + 1)
            .copied()
            .unwrap_or(self.rows.len());
        let top = self.top.unwrap_or(self.bottom);
        let tall = end - start > height;
        // Leave the viewport alone when a tall block is already partly visible.
        let wanted = if tall && start < top + height && end > top {
            None
        } else if start < top || tall {
            Some(start)
        } else if end > top + height {
            Some(end - height)
        } else {
            None
        };
        if let Some(wanted) = wanted {
            self.top = (wanted < self.bottom).then_some(wanted);
        }
    }

    /// Whether block `owner` opens and closes: some of it is left out, or it is open.
    fn folds(&self, owner: usize) -> bool {
        self.opened.contains(&owner)
            || self.block_items(owner).any(|i| {
                let end = self.starts.get(i + 1).copied().unwrap_or(self.rows.len());
                self.starts
                    .get(i)
                    .is_some_and(|&start| self.rows[start..end].iter().any(|row| row.fold))
            })
    }

    /// Opens the selected block in place, or closes it.
    pub(super) fn toggle(&mut self) {
        if let Some(i) = self.selected
            && !matches!(self.items[i], Item::Answer { .. })
        {
            self.toggle_block(i);
        }
    }

    fn toggle_block(&mut self, i: usize) {
        // Anchor the displayed row before the block changes height, even when following the tail.
        self.top = Some(self.top.unwrap_or(self.bottom));
        if !self.opened.remove(&i) {
            self.opened.insert(i);
        }
        self.redraw(i);
        if self.items[i].summary() {
            self.redraw(i + 1);
        }
    }

    pub(super) fn hide_mouse_target(&mut self) {
        self.cancel_drag();
        self.visible.clear();
    }

    pub(super) fn cancel_drag(&mut self) {
        self.end_drag();
    }

    /// Lets go of the drag; a pane that followed the latest output when it started, and was not scrolled
    /// since, follows it again.
    fn end_drag(&mut self) -> Option<Drag> {
        let drag = self.drag.take()?;
        if drag.followed && self.top == Some(drag.top) {
            self.top = None;
        }
        Some(drag)
    }

    /// The row of the transcript, or of its live part after it, at `index`.
    fn row_at(&self, index: usize) -> Option<&Row> {
        match index.checked_sub(self.rows.len()) {
            None => self.rows.get(index),
            Some(live) => self.live.get(live),
        }
    }

    pub(super) fn press(&mut self, column: u16, row: u16) {
        self.end_drag();
        let area = conversation_area(self.area);
        if !area.contains((column, row).into()) {
            return;
        }
        let offset = usize::from(row - area.y);
        if offset >= self.visible.len() {
            return;
        }
        let top = self.top.unwrap_or(self.bottom);
        let anchor = (top + offset, usize::from(column - area.x));
        let now = std::time::Instant::now();
        let count = match self.clicks {
            Some((when, at, count)) if at == anchor.0 && now - when < CLICKS => count + 1,
            _ => 1,
        };
        self.clicks = Some((now, anchor.0, count));
        self.drag = Some(Drag {
            anchor,
            end: anchor,
            moved: false,
            block: self.block_at_row(offset),
            top,
            followed: self.top.is_none(),
        });
        // Output arriving while you drag does not move the text under the pointer.
        self.top = Some(top);
    }

    fn block_at_row(&self, row: usize) -> Option<usize> {
        let index = self.top.unwrap_or(self.bottom) + row;
        if self.visible.get(row)?.line.spans.is_empty() || index >= self.rows.len() {
            return None;
        }
        self.starts
            .partition_point(|&start| start <= index)
            .checked_sub(1)
            .and_then(|i| self.block_owners[i])
    }

    /// Paint only the visible rows, leaving the keyboard selection and cached transcript alone.
    fn draw_hover(&self, f: &mut Frame, pointer: Position, uncovered: Rect) {
        let area = conversation_area(self.area);
        let uncovered = area.intersection(uncovered);
        if self.drag.is_some() || !uncovered.contains(pointer) {
            return;
        }
        let Some(i) = self.block_at_row(usize::from(pointer.y - area.y)) else {
            return;
        };
        // Only what a click opens or closes lights up under the pointer.
        if self.selected == Some(i)
            || (self.items[i].is_patch() && self.opened.contains(&i))
            || !self.folds(i)
        {
            return;
        }
        for (offset, row) in self.visible.iter().enumerate() {
            let y = area.y + offset as u16;
            if y < uncovered.y || y >= uncovered.bottom() || self.block_at_row(offset) != Some(i) {
                continue;
            }
            let mut line = row.line.clone();
            super::block::highlight(&mut line, super::theme::theme());
            f.render_widget(line, Rect::new(area.x, y, uncovered.right() - area.x, 1));
        }
    }

    pub(super) fn motion(&mut self, column: u16, row: u16) {
        if self.drag.is_none() || self.visible.is_empty() {
            return;
        }
        let area = conversation_area(self.area);
        // Dragged past the top or the bottom, the pane scrolls on.
        if row < area.y {
            self.scroll(true, 1);
        } else if row >= area.bottom() {
            self.scroll(false, 1);
        }
        let top = self.top.unwrap_or(self.bottom);
        let offset = usize::from(row.saturating_sub(area.y)).min(self.visible.len() - 1);
        let end = (
            top + offset,
            usize::from(column.saturating_sub(area.x).min(area.width - 1)),
        );
        if let Some(drag) = &mut self.drag {
            drag.moved |= end != drag.anchor;
            drag.end = end;
        }
    }

    /// The button let go: what the drag selected, to copy, or for a click the block opened or closed, and for a
    /// third click in a row the block's source to copy. With what it is, for saying what was copied.
    pub(super) fn release(&mut self, _column: u16, _row: u16) -> Option<(String, String)> {
        // Where the button comes up is not where the selection ends: the last motion said that.
        let drag = self.end_drag()?;
        if !drag.moved {
            let block = drag.block?;
            if self.clicks.is_some_and(|(_, _, count)| count >= 3) {
                self.clicks = None;
                return Some(self.source(block));
            }
            if self.folds(block) {
                self.toggle_block(block);
            }
            return None;
        }
        let (first, last) = (drag.anchor.min(drag.end), drag.anchor.max(drag.end));
        let text = row::copy((first.0..=last.0).filter_map(|i| {
            self.row_at(i)
                .map(|row| (row, drag.columns(i, row.text.clone())))
        }));
        (!text.is_empty()).then(|| (text, "selection".to_owned()))
    }

    /// Lets go of the selection.
    pub(super) fn deselect(&mut self) {
        if let Some(i) = self.selected.take() {
            self.redraw_block(i);
        }
    }

    /// The selected block's source text and label.
    pub(super) fn chosen(&self) -> Option<(String, String)> {
        Some(self.source(self.selected?))
    }

    /// Block `owner`'s source text, and what it is.
    fn source(&self, owner: usize) -> (String, String) {
        let text = self
            .block_items(owner)
            .map(|i| self.items[i].copy_text())
            .collect();
        (text, self.items[owner].kind())
    }

    /// Scrolls when the pointer is over the pane as last drawn; a pane hidden or covered since does not scroll.
    pub(super) fn wheel(&mut self, column: u16, row: u16, up: bool) {
        if !self.visible.is_empty() && self.area.contains((column, row).into()) {
            self.scroll(up, 3);
        }
    }

    pub(super) fn page(&mut self, up: bool) {
        self.scroll(up, usize::from(self.area.height.saturating_sub(1).max(1)));
    }

    fn scroll(&mut self, up: bool, rows: usize) {
        let top = self.top.unwrap_or(self.bottom);
        let next = if up {
            top.saturating_sub(rows)
        } else {
            top.saturating_add(rows)
        };
        self.top = (next < self.bottom).then_some(next);
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, tick: usize, live: Vec<Row>) {
        if area != self.area {
            self.drag = None;
        }
        self.area = area;
        if self.drag.is_none() {
            self.live = live;
        }
        let live = &self.live;
        let height = usize::from(area.height);
        self.bottom = (self.rows.len() + live.len()).saturating_sub(height);
        self.top = self.top.filter(|&top| top < self.bottom);
        let top = self.top.unwrap_or(self.bottom);
        let mut visible = self.rows[top.min(self.rows.len())..]
            .iter()
            .chain(live.iter().skip(top.saturating_sub(self.rows.len())))
            .take(height)
            .cloned()
            .collect::<Vec<_>>();
        let first = self.starts.partition_point(|start| start + 1 < top);
        for (i, start) in self.starts.iter().enumerate().skip(first) {
            let Some(row) = visible.get_mut(start + 1 - top) else {
                break;
            };
            if !self.opened.contains(&i)
                && let Some(mut head) = self.items[i].timed_command_head(self.width, tick)
            {
                if self.selected == Some(i) {
                    super::block::highlight(&mut head, super::theme::theme());
                }
                row.line = head;
            }
        }
        self.visible = visible;
        self.draw_visible(f);
    }

    fn draw_visible(&self, f: &mut Frame) {
        let area = conversation_area(self.area);
        let top = self.top.unwrap_or(self.bottom);
        for (offset, row) in self.visible.iter().enumerate() {
            let y = area.y + offset as u16;
            if row.full_width
                && let Some(fill) = row.line.spans.first().and_then(|s| s.style.bg)
            {
                f.buffer_mut().set_style(
                    Rect::new(self.area.x, y, self.area.width, 1),
                    Style::new().bg(fill),
                );
            }
            f.render_widget(&row.line, Rect::new(area.x, y, area.width, 1));
            if let Some(drag) = self.drag {
                let columns = drag.columns(top + offset, row.text.clone());
                for (x, symbol) in row::graphemes(&row.line, columns) {
                    f.buffer_mut().set_style(
                        Rect::new(area.x + x as u16, y, symbol.width() as u16, 1),
                        Style::new().add_modifier(Modifier::REVERSED),
                    );
                }
            }
        }
    }
}

impl App {
    pub(super) fn draw_screen(&mut self, f: &mut Frame) {
        if self
            .toast
            .as_ref()
            .is_some_and(|t| t.expires <= std::time::Instant::now())
        {
            self.toast = None;
        }
        let area = f.area();
        f.buffer_mut().set_style(area, super::theme::theme().base());
        let (screen, sidebar) = self.sidebar_layout(area);
        let dock = self.pane_height(screen.width, screen.height);
        let area = Rect {
            height: screen.height.saturating_sub(dock),
            ..screen
        };
        // A subagent shown on a wide screen: the session on the left, the subagent on the right.
        let side = self.focused.is_some() && area.width >= SIDE_BY_SIDE;
        let area = if side {
            let left = Rect {
                width: (area.width - 1) / 2,
                ..area
            };
            let width = usize::from(conversation_area(left).width);
            let activity = self.activity_line(self.main_view_ref(), width, false);
            if let Some(focused) = self.focused.as_mut() {
                focused.transcript.update(&mut focused.session, width);
                let live = Self::transcript_preview(
                    &focused.transcript.items,
                    &focused.session,
                    width,
                    activity,
                );
                focused.transcript.draw(f, left, self.tick, live);
            }
            super::layout::vrule(f, left.right(), area);
            Rect {
                x: left.right() + 1,
                width: area.width - left.width - 1,
                ..area
            }
        } else {
            if let Some(focused) = self.focused.as_mut() {
                focused.transcript.hide_mouse_target();
            }
            area
        };
        let width = usize::from(conversation_area(area).width);
        self.transcript.update(&mut self.view, width);
        let activity = self.activity_line(&self.view, width, true);
        let live = Self::transcript_preview(&self.transcript.items, &self.view, width, activity);
        self.transcript.draw(f, area, self.tick, live);
        self.draw_controls(
            f,
            Rect {
                y: area.bottom(),
                height: dock,
                ..screen
            },
        );
        self.draw_sidebar(f, sidebar);
        self.draw_bar(f, screen, area.bottom());
        if let Some(pointer) = self.pointer {
            let uncovered = if sidebar.is_empty() {
                screen
            } else {
                Rect {
                    width: sidebar.x - screen.x,
                    ..screen
                }
            };
            self.transcript.draw_hover(f, pointer, uncovered);
            if let Some(focused) = &self.focused {
                focused.transcript.draw_hover(f, pointer, uncovered);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{
        Event as Input, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind,
    };
    use manifatura::{Event, Message};
    use ratatui::{Terminal, backend::TestBackend, text::Line};

    #[tokio::test]
    async fn patch_colours_survive_hover_and_keyboard_selection() {
        let mut app = super::super::tests::loading_app();
        app.view.apply(&Event::ActionStarted {
            turn: "t".into(), call_id: "p".into(), name: "apply_patch".into(),
            input: serde_json::json!({"input": "*** Begin Patch\n*** Update File: src/lib.rs\n-old\n+new\n*** End Patch"}),
        });
        app.view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "p".into(),
            name: "apply_patch".into(),
            outcome: Ok(crate::ui::tool_result("done", false)),
            sent: crate::ui::tool_result("done", false),
            duration_ms: 0,
        });
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| app.draw_screen(f)).unwrap();
        let patch = app
            .transcript
            .items
            .iter()
            .position(Item::is_patch)
            .unwrap();
        let y = app.transcript.starts[patch] as u16 + 1;
        assert!(app.transcript.folds(patch));
        app.transcript.press(2, y);
        app.transcript.release(2, y);
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert!(term.backend().to_string().contains("+ new"));
        let baseline = term.backend().buffer().clone();
        app.input(Input::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 2,
            row: y,
            modifiers: KeyModifiers::NONE,
        }))
        .await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert_eq!(term.backend().buffer(), &baseline);
        app.input(Input::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)))
            .await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert_eq!(app.transcript.selected, Some(patch));
        for row in y..app.transcript.rows.len() as u16 {
            for column in 0..80 {
                assert_eq!(
                    term.backend().buffer()[(column, row)],
                    baseline[(column, row)]
                );
            }
        }
    }

    #[tokio::test]
    async fn hovering_paints_the_keyboard_colours_without_selecting_the_block() {
        let mut app = super::super::tests::loading_app();
        app.view.push(Item::Reasoning {
            text: "first\nthen more".into(),
            seconds: Some(2),
        });
        app.view.push(Item::answer("second"));
        app.sidebar = true;
        let mut term = Terminal::new(TestBackend::new(80, 18)).unwrap();
        term.draw(|f| app.draw_screen(f)).unwrap();
        let x = conversation_area(app.transcript.area).x;
        let y = (app.transcript.starts[0] + 1) as u16;
        let baseline = term.backend().buffer().clone();
        let hover = |column, row| {
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        app.input(hover(x, y)).await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        let hovered = term.backend().buffer().clone();
        assert_ne!(hovered[(x, y)].bg, baseline[(x, y)].bg);
        assert!(app.transcript.chosen().is_none());
        // The answer opens to nothing more: it does not light up.
        let answer = (app.transcript.starts[1] + 1) as u16;
        app.input(hover(x, answer)).await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert_eq!(term.backend().buffer(), &baseline);
        app.input(hover(app.sidebar_area.x, y)).await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert_eq!(term.backend().buffer(), &baseline);
        for _ in 0..2 {
            app.input(Input::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)))
                .await;
        }
        term.draw(|f| app.draw_screen(f)).unwrap();
        for row in 0..app.transcript.starts[1] as u16 {
            for column in x..app.sidebar_area.x {
                assert_eq!(
                    term.backend().buffer()[(column, row)],
                    hovered[(column, row)]
                );
            }
        }
    }

    #[tokio::test]
    async fn sidebar_scroll_reaches_wrapped_model_without_scrolling_the_transcript() {
        let mut app = super::super::tests::loading_app();
        let changes = (0..12)
            .map(|i| {
                format!("*** Add File: long-directory-name/nested-directory/file-{i:02}.rs\n+item")
            })
            .collect::<Vec<_>>()
            .join("\n");
        app.view.apply(&Event::ActionStarted {
            turn: "t".into(), call_id: "p".into(), name: "apply_patch".into(),
            input: serde_json::json!({"input": format!("*** Begin Patch\n{changes}\n*** End Patch")}),
        });
        app.view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "p".into(),
            name: "apply_patch".into(),
            outcome: Ok(crate::ui::tool_result("done", false)),
            sent: crate::ui::tool_result("done", false),
            duration_ms: 0,
        });
        assert!(
            !app.sidebar_lines()
                .iter()
                .any(|l| l.to_string() == "CHANGES")
        );
        app.model = format!("{}last-model", "provider/".repeat(60));
        for i in 0..40 {
            app.view.push(Item::User(format!("message {i}")));
        }
        let mut term = Terminal::new(TestBackend::new(99, 12)).unwrap();
        app.input(Input::Key(KeyEvent::new(
            KeyCode::Char('b'),
            KeyModifiers::CONTROL,
        )))
        .await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert_eq!(app.transcript.area.width, 99);
        app.input(Input::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 98,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }))
        .await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert_eq!(app.sidebar_top, 3);
        for _ in 0..3 {
            app.input(Input::Key(KeyEvent::new(
                KeyCode::PageDown,
                KeyModifiers::SHIFT,
            )))
            .await;
            term.draw(|f| app.draw_screen(f)).unwrap();
        }
        let last_row: String = (app.sidebar_area.x..app.sidebar_area.right())
            .map(|x| term.backend().buffer()[(x, 11)].symbol())
            .collect();
        assert!(last_row.contains("high"), "{last_row}");
        assert!(app.transcript.top.is_none());
        let top = app.sidebar_top;
        app.input(Input::Key(KeyEvent::from(KeyCode::PageUp))).await;
        assert!(app.transcript.top.is_some());
        assert_eq!(app.sidebar_top, top);
        let mut wide = Terminal::new(TestBackend::new(100, 12)).unwrap();
        wide.draw(|f| app.draw_screen(f)).unwrap();
        assert_eq!(app.transcript.area.width, 64);
        assert_eq!(app.sidebar_top, top);
    }

    #[test]
    fn a_click_toggles_the_block_but_a_drag_copies_visible_text() {
        let mut view = View::new();
        view.push(Item::Reasoning {
            text: "question\nand what came of it".into(),
            seconds: Some(2),
        });
        let mut transcript = Transcript::default();
        let area = Rect::new(3, 1, 45, 10);
        let body = conversation_area(area);
        let mut term = Terminal::new(TestBackend::new(60, 15)).unwrap();
        transcript.update(&mut view, body.width.into());
        let live = vec![Line::raw("界abc").into(), Line::raw("next").into()];
        term.draw(|f| transcript.draw(f, area, 0, live.clone()))
            .unwrap();
        let y = area.y + transcript.rows.len() as u16;
        transcript.press(body.x + 1, y + 1);
        transcript.motion(body.x + 1, y);
        term.draw(|f| transcript.draw(f, area, 0, vec![Line::raw("new output").into()]))
            .unwrap();
        assert!(
            term.backend().buffer()[(body.x + 2, y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert_eq!(
            transcript
                .release(body.x + 1, y)
                .map(|(text, _)| text)
                .as_deref(),
            Some("界abc\nne")
        );
        assert!(transcript.opened.is_empty());

        let row = transcript
            .rows
            .iter()
            .position(|line| line.to_string().contains("question"))
            .unwrap();
        for opened in [true, false] {
            term.draw(|f| transcript.draw(f, area, 0, vec![])).unwrap();
            transcript.press(body.x + 2, area.y + row as u16);
            assert_eq!(transcript.release(body.x + 2, area.y + row as u16), None);
            assert_eq!(transcript.opened.contains(&0), opened);
        }
    }

    /// A transcript of `items` drawn in a pane of `width` by `height` at the screen's top left.
    fn drawn(
        items: Vec<Item>,
        width: u16,
        height: u16,
    ) -> (Transcript, Terminal<TestBackend>, Rect) {
        let mut view = View::new();
        for item in items {
            view.push(item);
        }
        let mut transcript = Transcript::default();
        let area = Rect::new(0, 0, width, height);
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        transcript.update(&mut view, conversation_area(area).width.into());
        term.draw(|f| transcript.draw(f, area, 0, Vec::new()))
            .unwrap();
        (transcript, term, conversation_area(area))
    }

    /// The screen row showing `text`.
    fn row_of(transcript: &Transcript, text: &str) -> u16 {
        transcript
            .visible
            .iter()
            .position(|row| row.to_string().contains(text))
            .unwrap() as u16
    }

    #[test]
    fn sent_prompt_matches_the_editor_across_the_entire_pane() {
        for (width, sidebar) in [(35, false), (82, false), (120, true)] {
            let mut app = super::super::tests::loading_app();
            app.sidebar = sidebar;
            let prompt = "First line with several words before the wrap 古.\nA\tSecond line";
            app.input.insert_str(prompt);
            app.view.push(Item::User(prompt.into()));
            let mut term = Terminal::new(TestBackend::new(width, 26)).unwrap();
            term.draw(|f| app.draw_screen(f)).unwrap();
            let buf = term.backend().buffer();
            let area = app.transcript.area;
            let x = conversation_area(area).x;
            let markers: Vec<_> = (0..26).filter(|&y| buf[(x, y)].symbol() == "›").collect();
            let [sent, draft] = markers[..] else {
                panic!("{markers:?}")
            };
            let height = app.transcript.rows.len() as u16 - 1;
            for dy in 0..height {
                for col in area.x..area.right() {
                    let a = &buf[(col, sent - 1 + dy)];
                    let b = &buf[(col, draft - 1 + dy)];
                    assert_eq!((a.symbol(), a.bg), (b.symbol(), b.bg), "{width} {col} {dy}");
                    if a.symbol() != " " {
                        assert_eq!(a.style(), b.style(), "{width} {col} {dy}");
                    }
                }
            }
            let body = &app.transcript.rows[2..app.transcript.rows.len() - 1];
            assert_eq!(
                row::copy(body.iter().map(|r| (r, r.text.clone()))),
                prompt.replace('\t', "   ")
            );
        }
    }

    #[test]
    fn live_copy_omits_the_assistant_label_and_wraps() {
        let mut view = View::new();
        let text = "One long reply still being written.";
        view.apply(&Event::TextDelta {
            turn: "t".into(),
            text: text.into(),
        });
        let (mut transcript, mut term, area) = drawn(vec![], 26, 10);
        let live =
            App::transcript_preview(&transcript.items, &view, area.width.into(), Line::default());
        let last = live.len() as u16 - 1;
        assert!(last > 1);
        term.draw(|f| transcript.draw(f, f.area(), 0, live))
            .unwrap();
        transcript.press(area.x, 1);
        transcript.motion(area.right() - 1, last);
        assert_eq!(transcript.release(area.right() - 1, last).unwrap().0, text);
    }

    #[test]
    fn a_drag_over_an_answer_copies_its_text_as_written_and_not_its_edge() {
        let answer = "I'm rho, a coding agent working in your terminal. I can read and change code, \
                      run commands and look things up.\n\nWhat changes anything waits for your approval.";
        let (mut transcript, mut term, body) = drawn(vec![Item::answer(answer)], 40, 20);
        let first = body.y + row_of(&transcript, "I'm rho");
        let last = body.y + row_of(&transcript, "approval.");
        assert!(last > first + 2, "the answer wraps");
        // From the edge of its first row to past the end of its last.
        transcript.press(body.x, first);
        transcript.motion(body.right() - 1, last);
        term.draw(|f| transcript.draw(f, transcript.area, 0, Vec::new()))
            .unwrap();
        let buffer = term.backend().buffer();
        assert!(
            !buffer[(body.x, first)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            buffer[(body.x + 2, first)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !buffer[(body.right() - 1, last)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        let copied = transcript.release(body.x, last + 3).map(|(text, _)| text);
        assert_eq!(
            copied.as_deref(),
            Some(answer),
            "where it is let go moves nothing"
        );
    }

    #[test]
    fn a_drag_holds_while_the_pane_scrolls_under_it() {
        let items = (0..30)
            .map(|i| Item::User(format!("message {i}")))
            .collect();
        let (mut transcript, mut term, body) = drawn(items, 40, 10);
        let start = body.y + row_of(&transcript, "message 29");
        transcript.press(body.right() - 1, start);
        // The wheel goes back up, then the pointer goes to an earlier message.
        transcript.wheel(body.x + 1, body.y + 1, true);
        term.draw(|f| transcript.draw(f, transcript.area, 0, Vec::new()))
            .unwrap();
        let earlier = body.y + row_of(&transcript, "message 27");
        transcript.motion(body.x + 2, earlier);
        let copied = transcript.release(body.x + 2, earlier).unwrap().0;
        assert!(copied.starts_with("message 27"), "{copied}");
        assert!(copied.ends_with("message 29"), "{copied}");
        assert!(!copied.contains('›'), "{copied}");
    }

    #[test]
    fn a_third_click_copies_the_block_it_is_on() {
        let answer = "First paragraph.\n\nSecond paragraph.";
        let (mut transcript, _term, body) = drawn(vec![Item::answer(answer)], 40, 12);
        let row = body.y + row_of(&transcript, "Second");
        for _ in 0..2 {
            transcript.press(body.x + 3, row);
            assert_eq!(transcript.release(body.x + 3, row), None);
        }
        transcript.press(body.x + 3, row);
        let (text, what) = transcript.release(body.x + 3, row).unwrap();
        assert_eq!(text, answer);
        assert_eq!(what, "the answer");
    }

    #[tokio::test]
    async fn a_streamed_reply_is_one_selectable_block_even_from_its_table() {
        let mut app = super::super::tests::loading_app();
        let mut term = Terminal::new(TestBackend::new(72, 36)).unwrap();
        let first = "First paragraph.\n\n";
        let table = "| Item | State |\n| --- | --- |\n| Example | Ready |\n\n";
        let last = "Last paragraph.";
        app.view.push(Item::answer("Earlier reply."));
        app.view.apply(&Event::TextDelta {
            turn: "t".into(),
            text: first.into(),
        });
        term.draw(|frame| app.draw_screen(frame)).unwrap();
        app.view
            .notice(super::super::Level::Info, "A notice between chunks.");
        app.view.apply(&Event::TextDelta {
            turn: "t".into(),
            text: format!("{table}{last}"),
        });
        let reply = format!("{first}{table}{last}");
        app.view.apply(&Event::MessageAppended {
            entry: "e".into(),
            turn: "t".into(),
            message: Message::assistant(&reply),
            call: None,
        });
        term.draw(|frame| app.draw_screen(frame)).unwrap();
        let body = conversation_area(app.transcript.area);
        let row = |needle: &str| {
            body.y
                + app
                    .transcript
                    .visible
                    .iter()
                    .position(|line| line.to_string().contains(needle))
                    .unwrap_or_else(|| panic!("missing row for {needle}")) as u16
        };
        let (earlier_y, first_y, notice_y, table_y, last_y) = (
            row("Earlier reply"),
            row("First paragraph"),
            row("A notice"),
            row("Example"),
            row("Last paragraph"),
        );
        // Alt-↑ selects the reply whole: its paragraphs and its table, not the notice between them.
        app.input(Input::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)))
            .await;
        term.draw(|frame| app.draw_screen(frame)).unwrap();
        let highlighted =
            |y| term.backend().buffer()[(body.x + 5, y)].bg == super::super::theme::theme().select;
        assert!(highlighted(first_y));
        assert!(highlighted(table_y));
        assert!(highlighted(last_y));
        assert!(!highlighted(earlier_y));
        assert!(!highlighted(notice_y));
        assert_eq!(app.transcript.chosen().unwrap().0, reply);
        app.input(Input::Key(KeyEvent::from(KeyCode::Char('@'))))
            .await;
        assert!(app.text().contains(&reply));
        app.input(Input::Paste("pasted\r\ntext".into())).await;
        assert!(app.text().ends_with("pasted\ntext"));
    }

    #[test]
    fn exploration_merges_across_frames_but_stops_at_commentary() {
        use manifatura::{Content, Phase, Role};
        let mut view = View::new();
        let mut live = Transcript::default();
        let mut history = Vec::new();
        for id in ["a", "b", "c"] {
            if id == "c" {
                let message = Message::new(
                    Role::Assistant,
                    vec![Content::Text {
                        text: "Checking the caller.".into(),
                        phase: Some(Phase::Commentary),
                    }],
                );
                view.apply(&Event::MessageAppended {
                    turn: "t".into(),
                    entry: "note".into(),
                    message: message.clone(),
                    call: None,
                });
                history.push(message);
            }
            let input = serde_json::json!({"path":format!("{id}.rs")});
            view.apply(&Event::ActionStarted {
                turn: "t".into(),
                call_id: id.into(),
                name: "read".into(),
                input: input.clone(),
            });
            view.apply(&Event::ActionResult {
                turn: "t".into(),
                call_id: id.into(),
                name: "read".into(),
                outcome: Ok(crate::ui::tool_result("line", false)),
                sent: crate::ui::tool_result("line", false),
                duration_ms: 0,
            });
            live.update(&mut view, 60);
            history.push(Message::new(
                Role::Assistant,
                vec![Content::ToolCall {
                    id: id.into(),
                    name: "read".into(),
                    input,
                }],
            ));
            history.push(Message::new(
                Role::Tool,
                vec![Content::ToolResult {
                    call_id: id.into(),
                    output: "line".into(),
                    is_error: false,
                }],
            ));
        }
        assert!(
            matches!(live.items.as_slice(), [Item::Explored(first), Item::Update { .. }, Item::Explored(last)] if first.len() == 2 && last.len() == 1)
        );
        let mut replay = Transcript::default();
        let mut stored = View::new();
        stored.replay(&history);
        replay.update(&mut stored, 60);
        assert_eq!(live.rows, replay.rows);
        assert_eq!(live.starts, replay.starts);
    }

    #[test]
    fn five_parallel_reads_leave_the_previous_answer_stationary_until_the_summary() {
        let mut app = super::super::tests::loading_app();
        let mut term = Terminal::new(TestBackend::new(72, 18)).unwrap();
        for i in 0..8 {
            app.view.push(Item::answer(&format!("answer {i}")));
        }
        let draw = |app: &mut App, term: &mut Terminal<TestBackend>| {
            term.draw(|frame| app.draw_screen(frame)).unwrap();
            let screen = term.backend().to_string();
            screen
                .lines()
                .position(|row| row.contains("answer 7"))
                .unwrap()
        };
        let original = draw(&mut app, &mut term);
        for i in 0..5 {
            app.view.apply(&Event::ActionStarted {
                turn: "t".into(),
                call_id: i.to_string(),
                name: "read".into(),
                input: serde_json::json!({"path":format!("file{i}.rs")}),
            });
            assert!(app.view.running_label().unwrap().contains("file0.rs"));
            assert_eq!(draw(&mut app, &mut term), original);
        }
        for i in 0..5 {
            app.view.apply(&Event::ActionResult {
                turn: "t".into(),
                call_id: i.to_string(),
                name: "read".into(),
                outcome: Ok(crate::ui::tool_result("line", false)),
                sent: crate::ui::tool_result("line", false),
                duration_ms: 0,
            });
            let position = draw(&mut app, &mut term);
            if i < 4 {
                assert_eq!(position, original);
            } else {
                assert_eq!(position + 2, original); // separator and summary
            }
        }
        assert_eq!(term.backend().to_string().matches("Explored").count(), 1);
    }

    #[test]
    fn polling_a_background_command_does_not_shift_the_transcript() {
        let app = super::super::tests::loading_app();
        let mut view = View::new();
        view.apply(&Event::ActionStarted {
            turn: "t".into(),
            call_id: "c".into(),
            name: "exec_command".into(),
            input: serde_json::json!({"cmd": "build"}),
        });
        view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "c".into(),
            name: "exec_command".into(),
            outcome: Ok(crate::ui::tool_result(
                "Process running with session ID 2\nOutput:\n",
                false,
            )),
            sent: crate::ui::tool_result("Process running with session ID 2\nOutput:\n", false),
            duration_ms: 0,
        });
        for i in 0..8 {
            view.push(Item::answer(&format!("answer {i}")));
        }
        let mut transcript = Transcript::default();
        let mut term = Terminal::new(TestBackend::new(72, 12)).unwrap();
        let mut last_answer_row = |view: &mut View| {
            term.draw(|f| {
                let width = conversation_area(f.area()).width.into();
                transcript.update(view, width);
                let status = app.activity_line(view, width, false);
                transcript.draw(
                    f,
                    f.area(),
                    0,
                    App::transcript_preview(&transcript.items, view, width, status),
                );
            })
            .unwrap();
            term.backend()
                .to_string()
                .lines()
                .position(|row| row.contains("answer 7"))
                .unwrap()
        };
        let thinking = last_answer_row(&mut view);
        view.apply(&Event::ActionStarted {
            turn: "t".into(),
            call_id: "poll".into(),
            name: "write_stdin".into(),
            input: serde_json::json!({"session_id": 2, "chars": ""}),
        });
        assert_eq!(last_answer_row(&mut view), thinking);
        view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "poll".into(),
            name: "write_stdin".into(),
            outcome: Ok(crate::ui::tool_result(
                "Process running with session ID 2\nOutput:\n",
                false,
            )),
            sent: crate::ui::tool_result("Process running with session ID 2\nOutput:\n", false),
            duration_ms: 0,
        });
        assert_eq!(last_answer_row(&mut view), thinking);
    }

    #[test]
    fn adjacent_running_commands_refresh_their_own_rows() {
        let mut view = View::new();
        let mut transcript = Transcript::default();
        for id in ["one", "two", "three"] {
            view.apply(&Event::ActionStarted {
                turn: "t".into(),
                call_id: id.into(),
                name: "exec_command".into(),
                input: serde_json::json!({"cmd":id}),
            });
            transcript.update(&mut view, 60);
        }
        let mut term = Terminal::new(TestBackend::new(64, 3)).unwrap();
        term.draw(|f| transcript.draw(f, f.area(), 4, vec![]))
            .unwrap();
        assert_eq!(transcript.starts, [0, 2, 4]);
        assert_eq!(transcript.visible.len(), 3);
        assert_eq!(transcript.visible[1], Row::default());
        for (row, cmd) in transcript.visible.iter().step_by(2).zip(["two", "three"]) {
            assert!(row.to_string().starts_with(&format!("  ● Running {cmd}")));
        }
    }

    #[test]
    fn switching_verbosity_preserves_the_gap_before_the_next_running_command() {
        let mut view = View::new();
        let mut transcript = Transcript::default();
        for id in ["one", "two"] {
            view.apply(&Event::ActionStarted {
                turn: "t".into(),
                call_id: id.into(),
                name: "exec_command".into(),
                input: serde_json::json!({"cmd":id}),
            });
        }
        transcript.update(&mut view, 60);
        assert_eq!(transcript.starts, [0, 2]);
        view.verbosity = crate::paths::Verbosity::Verbose;
        let report = "Process exited with code 0\nOutput:\nok";
        view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "one".into(),
            name: "exec_command".into(),
            outcome: Ok(crate::ui::tool_result(report, false)),
            sent: crate::ui::tool_result(report, false),
            duration_ms: 0,
        });
        transcript.update(&mut view, 60);
        let next = transcript.starts[1];
        assert_eq!(transcript.rows[next], Row::default());
        assert!(
            transcript.rows[next + 1]
                .to_string()
                .contains("Running two")
        );
    }

    #[test]
    fn foreground_command_finishes_in_its_start_row() {
        let mut view = View::new();
        let mut transcript = Transcript::default();
        view.apply(&Event::ActionStarted {
            turn: "t".into(),
            call_id: "c".into(),
            name: "exec_command".into(),
            input: serde_json::json!({"cmd":"check"}),
        });
        transcript.update(&mut view, 60);
        assert!(view.running_label().is_none());
        let mut term = Terminal::new(TestBackend::new(64, 8)).unwrap();
        for (tick, dot) in [(0, "•"), (4, "●")] {
            term.draw(|f| transcript.draw(f, f.area(), tick, vec![]))
                .unwrap();
            let line = transcript.visible[1].to_string();
            assert!(
                line.starts_with(&format!("  {dot} Running check")),
                "{line}"
            );
        }
        view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "c".into(),
            name: "exec_command".into(),
            outcome: Ok(crate::ui::tool_result(
                "Process exited with code 1\nOutput:\nproblem",
                false,
            )),
            sent: crate::ui::tool_result("Process exited with code 1\nOutput:\nproblem", false),
            duration_ms: 0,
        });
        transcript.update(&mut view, 60);
        assert_eq!(transcript.items.len(), 1);
        assert!(transcript.rows[1].to_string().contains("exit 1"));
        assert!(transcript.rows[2].to_string().contains("problem"));
    }

    #[test]
    fn polls_update_the_original_command_even_across_an_exit_notification() {
        let mut view = View::new();
        let mut transcript = Transcript::default();
        let call = |view: &mut View, id: &str, name: &str, input, output: &str| {
            view.apply(&Event::ActionStarted {
                turn: "t".into(),
                call_id: id.into(),
                name: name.into(),
                input,
            });
            view.apply(&Event::ActionResult {
                turn: "t".into(),
                call_id: id.into(),
                name: name.into(),
                outcome: Ok(crate::ui::tool_result(output, false)),
                sent: crate::ui::tool_result(output, false),
                duration_ms: 0,
            });
        };
        call(
            &mut view,
            "cmd",
            "exec_command",
            serde_json::json!({"cmd":"build"}),
            "Process running with session ID 2\nOutput:\nstart\n",
        );
        view.push(Item::answer("Meanwhile."));
        transcript.update(&mut view, 60);
        assert!(view.command_exit(2, 1, Vec::new()));
        for (id, report) in [
            (
                "poll1",
                "Process running with session ID 2\nOutput:\nchecking\n",
            ),
            (
                "poll2",
                "Process exited with code 1\nOutput:\nbuild failed\n",
            ),
        ] {
            call(
                &mut view,
                id,
                "write_stdin",
                serde_json::json!({"session_id":2,"chars":""}),
                report,
            );
            transcript.update(&mut view, 60);
            assert_eq!(transcript.items.len(), 2);
            assert_eq!(transcript.items[1], Item::answer("Meanwhile."));
            assert!(transcript.rows[1].to_string().contains("exit 1"));
        }
        let lines: Vec<_> = transcript
            .rows
            .iter()
            .map(|row| row.to_string().trim_end().to_owned())
            .collect();
        assert_eq!(
            lines[2..5],
            ["    start", "    checking", "    build failed"]
        );
    }

    #[test]
    fn consecutive_summaries_group_around_visible_failures() {
        let mut view = View::new();
        let mut transcript = Transcript::default();
        for (id, code) in [("one", 0), ("two", 0), ("three", 1), ("four", 0)] {
            view.apply(&Event::ActionStarted {
                turn: "t".into(),
                call_id: id.into(),
                name: "exec_command".into(),
                input: serde_json::json!({"cmd":id}),
            });
            view.apply(&Event::ActionResult {
                turn: "t".into(),
                call_id: id.into(),
                name: "exec_command".into(),
                outcome: Ok(crate::ui::tool_result(
                    format!("Process exited with code {code}\nOutput:\nlog\n"),
                    false,
                )),
                sent: crate::ui::tool_result(
                    format!("Process exited with code {code}\nOutput:\nlog\n"),
                    false,
                ),
                duration_ms: 0,
            });
        }
        view.apply(&Event::ActionStarted {
            turn: "t".into(),
            call_id: "search".into(),
            name: "grep".into(),
            input: serde_json::json!({"pattern":"needle"}),
        });
        view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "search".into(),
            name: "grep".into(),
            outcome: Ok(crate::ui::tool_result("match", false)),
            sent: crate::ui::tool_result("match", false),
            duration_ms: 0,
        });
        view.push(Item::answer("Done."));
        transcript.update(&mut view, 80);
        let text: Vec<_> = transcript
            .rows
            .iter()
            .map(|l| {
                l.to_string()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        assert_eq!(
            text,
            [
                "",
                "◦ Ran one",
                "◦ Ran two",
                "",
                "✗ Ran three exit 1",
                "log",
                "",
                "◦ Ran four",
                "◦ Explored 1 search",
                "",
                "",
                "ρ Done."
            ]
        );
        let theme = crate::ui::theme::theme();
        assert!(transcript.rows[1].fold);
        assert!(
            transcript.items[0]
                .open_lines(80)
                .iter()
                .any(|line| line.to_string().contains("log"))
        );
        let preview = &transcript.rows[5];
        assert_eq!(row::copy([(preview, preview.text.clone())]), "log");
        assert_eq!(transcript.rows[4].line.spans[0].style.fg, Some(theme.error));
        assert_eq!(transcript.rows[5].line.spans[2].style.fg, Some(theme.text));
        let compact = transcript.rows.clone();
        transcript.toggle_block(0);
        assert_eq!(transcript.rows[transcript.starts[1]], Row::default());
        transcript.toggle_block(0);
        assert_eq!(transcript.rows, compact);
        transcript.selected = Some(1);
        transcript.redraw(1);
        assert_eq!(
            transcript.rows[2].line.spans[0].style.bg,
            Some(theme.select)
        );
    }

    #[test]
    fn reply_spacing_survives_streaming_and_selection() {
        let mut view = View::new();
        let plan =
            view_plan(&serde_json::json!({"plan":[{"step":"Explain","status":"completed"}]}));
        let history = [
            plan,
            Item::Update {
                text: "Checked.".into(),
                opens: true,
            },
        ];
        view.apply(&Event::TextDelta {
            turn: "t".into(),
            text: "Done.".into(),
        });
        let live = App::transcript_preview(&history, &view, 32, Line::default());
        let answer = Item::answer("Done.");
        assert_eq!(live, answer.rows_after(&history, 32));
        assert!(live[1].text.is_empty());
        assert_eq!(live[..2], [Row::default(), Row::default()]);
        assert_eq!(
            answer.rows_after(&[Item::User("Hi".into())], 32),
            answer.rows(32)
        );
        let next = Item::Answer {
            text: "More.".into(),
            opens: false,
        };
        assert_eq!(next.rows_after(&history, 32), next.rows(32));

        let mut items = history.to_vec();
        items.push(answer);
        let (mut transcript, _, _) = drawn(items, 40, 12);
        transcript.selected = Some(2);
        transcript.redraw(2);
        let before = transcript.rows.clone();
        transcript.toggle();
        assert_eq!(transcript.rows, before);
    }

    #[test]
    fn a_turn_keeps_one_plan_block_brought_up_to_date() {
        let mut view = View::new();
        let mut transcript = Transcript::default();
        let plan = |status: &str| {
            let input = serde_json::json!({"plan": [{"step": "Explain it", "status": status}]});
            view_plan(&input)
        };
        view.push(Item::User("first".into()));
        view.push(plan("in_progress"));
        view.push(Item::answer("between"));
        transcript.update(&mut view, 60);
        view.push(plan("completed"));
        transcript.update(&mut view, 60);
        let plans = transcript.items.iter().filter(|i| i.is_plan()).count();
        assert_eq!(plans, 1);
        let text: String = transcript.rows.iter().map(|r| r.to_string()).collect();
        assert!(
            text.contains("✓ Explain it") && !text.contains("● Explain it"),
            "{text}"
        );
        // A new turn starts its own.
        view.push(Item::User("second".into()));
        view.push(plan("in_progress"));
        transcript.update(&mut view, 60);
        assert_eq!(transcript.items.iter().filter(|i| i.is_plan()).count(), 2);
    }

    /// A plan's block, as a finished `update_plan` call makes it.
    fn view_plan(input: &serde_json::Value) -> Item {
        let mut view = View::new();
        view.apply(&Event::ActionStarted {
            turn: "t".into(),
            call_id: "p".into(),
            name: "update_plan".into(),
            input: input.clone(),
        });
        view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "p".into(),
            name: "update_plan".into(),
            outcome: Ok(crate::ui::tool_result("Plan updated", false)),
            sent: crate::ui::tool_result("Plan updated", false),
            duration_ms: 0,
        });
        view.take_committed().remove(0)
    }

    #[test]
    fn alt_arrows_select_blocks_and_enter_opens_one_in_place() {
        let mut view = View::new();
        let mut transcript = Transcript::default();
        view.push(Item::User("first".into()));
        view.push(Item::Notice(super::super::Level::Info, "a notice".into()));
        for n in 0..12 {
            view.push(Item::answer(&format!("answer {n}")));
        }
        transcript.update(&mut view, 60);
        transcript.area = Rect::new(0, 0, 60, 6);
        transcript.bottom = transcript.rows.len().saturating_sub(6);
        // From the latest block back; the notice is not a block.
        transcript.select(-1);
        assert_eq!(transcript.selected, Some(13));
        for _ in 0..12 {
            transcript.select(-1);
        }
        assert_eq!(transcript.selected, Some(0));
        // It came into view, lit.
        let top = transcript.top.expect("scrolled up");
        assert!(top <= transcript.starts[0] + 1, "{top}");
        let row = &transcript.rows[transcript.starts[0] + 1];
        assert_eq!(
            row.line.spans[0].style.fg,
            Some(crate::ui::theme::theme().bright)
        );
        // Past the latest, back to the composer.
        for _ in 0..13 {
            transcript.select(1);
        }
        assert_eq!(transcript.selected, None);
    }

    #[test]
    fn expanding_a_block_keeps_the_viewport_at_its_previous_row() {
        for following in [true, false] {
            let mut view = View::new();
            let mut transcript = Transcript::default();
            view.push(Item::answer("Earlier reply"));
            view.push(Item::Reasoning {
                text: "details\n".repeat(20),
                seconds: None,
            });
            if !following {
                view.push(Item::answer("Later reply"));
            }
            let area = Rect::new(0, 0, 60, 5);
            let mut term = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
            transcript.update(&mut view, conversation_area(area).width.into());
            transcript.top = (!following).then_some(1);
            term.draw(|f| transcript.draw(f, area, 0, vec![])).unwrap();
            let before = transcript.top.unwrap_or(transcript.bottom);
            if following {
                transcript.select(-1);
                transcript.toggle();
            } else {
                let y = (transcript.starts[1] + 1 - before) as u16;
                transcript.press(3, y);
                transcript.release(3, y);
            }
            term.draw(|f| transcript.draw(f, area, 0, vec![])).unwrap();
            assert!(transcript.opened.contains(&1));
            assert_eq!(transcript.top, Some(before));
        }
    }

    #[test]
    fn a_changed_palette_rebuilds_cached_rows_at_the_same_width() {
        let mut view = View::new();
        view.push(Item::answer("first"));
        view.push(Item::answer("second"));
        let mut transcript = Transcript::default();
        transcript.update(&mut view, 60);
        transcript.top = Some(1);
        let original = transcript.rows.clone();
        // Simulate stale colours without changing the process-wide theme in parallel tests.
        transcript.palette = None;
        transcript.rows[1].line = Line::default();
        transcript.update(&mut view, 60);
        assert_eq!(transcript.rows, original);
        assert_eq!(transcript.top, Some(1));
    }

    #[test]
    fn resize_keeps_the_anchored_item_and_switching_conversations_resets_it() {
        let mut view = View::new();
        let mut transcript = Transcript::default();
        for n in 0..20 {
            view.push(Item::answer(&format!("item {n} {}", "detail ".repeat(24))));
        }
        transcript.update(&mut view, 90);
        // The first text row follows the separator.
        transcript.top = Some(transcript.starts[8] + 1);
        transcript.update(&mut view, 36);
        assert_eq!(transcript.top, Some(transcript.starts[8] + 1));
        assert!(
            transcript.rows[transcript.top.unwrap()]
                .to_string()
                .contains("item 8")
        );

        view.clear();
        view.push(Item::answer("other conversation"));
        transcript.update(&mut view, 36);
        assert_eq!(transcript.top, None);
        let text: Vec<_> = transcript
            .rows
            .iter()
            .map(|row| row.to_string().trim_end().to_owned())
            .collect();
        assert_eq!(text, ["", "ρ other conversation"]);
    }

    #[test]
    fn a_block_above_the_view_that_changes_height_leaves_the_text_in_place() {
        let mut view = View::new();
        view.push(Item::Reasoning {
            text: (0..30)
                .map(|n| format!("thought {n}"))
                .collect::<Vec<_>>()
                .join("\n\n"),
            seconds: Some(3),
        });
        for n in 0..30 {
            view.push(Item::User(format!("message {n:02}")));
        }
        let mut transcript = Transcript::default();
        let area = Rect::new(0, 0, 80, 10);
        let mut term = Terminal::new(TestBackend::new(80, 10)).unwrap();
        transcript.update(&mut view, conversation_area(area).width.into());
        term.draw(|f| transcript.draw(f, area, 0, vec![])).unwrap();
        let reasoning = transcript
            .items
            .iter()
            .position(|i| matches!(i, Item::Reasoning { .. }))
            .unwrap();
        let top = transcript.starts[reasoning + 1] + 4;
        transcript.top = Some(top);
        term.draw(|f| transcript.draw(f, area, 0, vec![])).unwrap();
        let before = transcript.visible[0].to_string();
        for _ in 0..2 {
            transcript.toggle_block(reasoning);
            term.draw(|f| transcript.draw(f, area, 0, vec![])).unwrap();
            assert_eq!(transcript.visible[0].to_string(), before);
        }
    }

    #[test]
    fn the_wheel_leaves_a_hidden_pane_alone() {
        let mut view = View::new();
        for n in 0..30 {
            view.push(Item::User(format!("message {n:02}")));
        }
        let mut transcript = Transcript::default();
        let area = Rect::new(0, 0, 80, 10);
        let mut term = Terminal::new(TestBackend::new(80, 10)).unwrap();
        transcript.update(&mut view, conversation_area(area).width.into());
        term.draw(|f| transcript.draw(f, area, 0, vec![])).unwrap();
        transcript.hide_mouse_target();
        transcript.wheel(5, 5, true);
        assert_eq!(transcript.top, None, "hidden: not scrolled");
        term.draw(|f| transcript.draw(f, area, 0, vec![])).unwrap();
        transcript.wheel(5, 5, true);
        assert!(transcript.top.is_some(), "drawn: scrolled");
    }

    #[tokio::test]
    async fn writing_stands_a_row_apart_like_thinking() {
        let mut app = super::super::tests::loading_app();
        app.view.push(Item::User("first question".into()));
        app.view.apply(&Event::TurnStarted { turn: "t".into() });
        let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
        // The status row, the row above it, and the status's column.
        let mut status = |app: &mut App| {
            term.draw(|f| app.draw_screen(f)).unwrap();
            let rows: Vec<String> = term
                .backend()
                .to_string()
                .lines()
                .map(str::to_owned)
                .collect();
            let at = rows.iter().position(|row| row.contains(" · 0s")).unwrap();
            let column = rows[at].find(|c: char| c != ' ' && c != '"').unwrap();
            (
                rows[at - 1]
                    .trim_matches(|c| c == ' ' || c == '"')
                    .to_owned(),
                column,
            )
        };
        let thinking = status(&mut app);
        app.view.apply(&Event::TextDelta {
            turn: "t".into(),
            text: "partial reply".into(),
        });
        let writing = status(&mut app);
        assert_eq!(thinking.0, "", "a blank row above while thinking");
        assert_eq!(writing, thinking, "and while writing, in the same column");
    }

    #[tokio::test]
    async fn activity_follows_the_latest_transcript_entry_in_a_split_view() {
        let mut app = super::super::tests::loading_app();
        let mut main = View::new();
        main.push(Item::User("first question".into()));
        main.apply(&Event::TurnStarted { turn: "t".into() });
        app.focused = Some(super::super::Focused {
            child: 0,
            session: main,
            transcript: Default::default(),
        });
        let mut term = Terminal::new(TestBackend::new(180, 32)).unwrap();
        for (entry, status) in [("first question", "Thinking"), ("partial reply", "Writing")] {
            term.draw(|f| app.draw_screen(f)).unwrap();
            let screen = term.backend().to_string();
            let left: Vec<_> = screen
                .lines()
                .filter_map(|line| line.split_once('│').map(|(l, _)| l))
                .collect();
            let entry_row = left.iter().position(|row| row.contains(entry)).unwrap();
            let status_row = left.iter().position(|row| row.contains(status)).unwrap();
            assert!(
                (entry_row + 1..=entry_row + 3).contains(&status_row),
                "{screen}"
            );
            if status == "Thinking" {
                app.main_view().apply(&Event::TextDelta {
                    turn: "t".into(),
                    text: "partial reply".into(),
                });
            }
        }
    }

    #[tokio::test]
    async fn scrolling_during_a_reply_keeps_the_composer() {
        let mut app = super::super::tests::loading_app();
        let mut term = Terminal::new(TestBackend::new(70, 16)).unwrap();
        let history = (0..24)
            .map(|n| format!("Paragraph {n:02}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        app.view.apply(&Event::TextDelta {
            turn: "t".into(),
            text: history.clone(),
        });
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert!(term.backend().to_string().contains("Paragraph 23"));
        app.input(Input::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 1,
            row: 2,
            modifiers: KeyModifiers::NONE,
        }))
        .await;
        app.input(Input::Key(KeyEvent::from(KeyCode::PageUp))).await;
        app.input(Input::Paste("draft text".into())).await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        let reading = term.backend().to_string();
        assert!(reading.contains("draft text") && !reading.contains("Paragraph 23"));

        app.view.apply(&Event::MessageAppended {
            entry: "e".into(),
            turn: "t".into(),
            message: Message::assistant(&history),
            call: None,
        });
        app.view.apply(&Event::TextDelta {
            turn: "next".into(),
            text: "unfinished final paragraph".into(),
        });
        term.draw(|f| app.draw_screen(f)).unwrap();
        let visible = term.backend().to_string();
        assert_eq!(
            reading.lines().take(9).collect::<Vec<_>>(),
            visible.lines().take(9).collect::<Vec<_>>()
        );
        for _ in 0..6 {
            app.input(Input::Key(KeyEvent::from(KeyCode::PageDown)))
                .await;
        }
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert!(
            term.backend()
                .to_string()
                .contains("unfinished final paragraph")
        );
        app.input(Input::Key(KeyEvent::from(KeyCode::PageUp))).await;
        term.draw(|f| app.draw_screen(f)).unwrap();
        assert!(
            !term
                .backend()
                .to_string()
                .contains("unfinished final paragraph")
        );
    }
}
