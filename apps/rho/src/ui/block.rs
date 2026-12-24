//! Blocks: how everything in a turn is drawn. A block is a run of rows behind a fill, led by an edge in the
//! colour of its kind, the kind and its target on the left of its first row and its facts (counts, time) and
//! status on the right, then an optional body. Blocks span the full width and never share a row.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

pub(crate) use super::row::INSET;
use super::row::{Row, Text};
use super::theme::{Theme, accent, dim, error, theme};

/// Where a block's status sits: the last thing on its first row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    None,
    Done,
    Failed,
    Running,
}

impl Status {
    fn span(self) -> Option<Span<'static>> {
        match self {
            Status::None => None,
            Status::Done => Some(Span::styled("✓", dim())),
            Status::Failed => Some(Span::styled("✗", error())),
            Status::Running => Some(Span::styled("⠋", accent())),
        }
    }
}

/// Alternate small and large dots without moving the action label.
pub(super) fn pulse(tick: usize) -> &'static str {
    if tick % 8 < 4 { "•" } else { "●" }
}

/// One block, before it is laid out at a width.
pub(crate) struct Block {
    edge: Option<Color>,
    activity: bool,
    pub(crate) fill: Color,
    /// The kind, bold in its colour, then what it acted on. Empty for a block that continues the one above.
    pub(crate) head: Vec<Span<'static>>,
    /// Counts, time, where it ran: grey, right-aligned.
    pub(crate) facts: String,
    pub(crate) status: Status,
    /// Rows under the head, already laid out at [`inner`] columns.
    pub(crate) body: Vec<Text>,
}

impl Block {
    /// A block of `kind`, in `colour`, about `target`.
    pub(crate) fn new(kind: &str, colour: Color, target: Vec<Span<'static>>) -> Self {
        let mut head = vec![Span::styled(
            kind.to_owned(),
            Style::new().fg(colour).add_modifier(Modifier::BOLD),
        )];
        if !target.is_empty() {
            head.push(Span::raw("  "));
            head.extend(target);
        }
        Self {
            edge: Some(colour),
            activity: false,
            fill: theme().block,
            head,
            facts: String::new(),
            status: Status::None,
            body: Vec::new(),
        }
    }

    pub(crate) fn facts(mut self, facts: impl Into<String>) -> Self {
        self.facts = facts.into();
        self
    }

    pub(crate) fn status(mut self, status: Status) -> Self {
        self.status = status;
        self
    }

    pub(crate) fn fill(mut self, fill: Color) -> Self {
        self.fill = fill;
        self
    }

    /// Keep the text columns but let routine activity sit directly on the transcript.
    pub(crate) fn quiet(mut self) -> Self {
        self.edge = None;
        self.fill = theme().answer;
        if let Some(kind) = self.head.first_mut() {
            kind.style = dim();
        }
        self
    }

    /// Routine actions use the gutter for status, leaving the right side for facts.
    pub(super) fn activity(mut self, verb: &str) -> Self {
        self.activity = true;
        self.head[0] = Span::styled(verb.to_owned(), dim().add_modifier(Modifier::BOLD));
        self
    }

    /// Normal tools sit one level below the conversation. Leave room for the target
    /// for a running timer only if it fits without reflowing the header.
    fn activity_rows(mut self, width: usize) -> Vec<Row> {
        let room = inner(width).saturating_sub(INSET);
        if let Some(gap) = self.head.get_mut(1) {
            gap.content = " ".into();
        }
        if self.status == Status::Done {
            for span in &mut self.head {
                span.style = span.style.patch(dim());
            }
        }
        let used: usize = self.head.iter().map(Span::width).sum();
        if !self.facts.is_empty()
            && (self.status != Status::Running || used + 2 + self.facts.width() <= room)
        {
            self.head
                .push(Span::styled(format!("  {}", self.facts), dim()));
        }
        let mut rows = Vec::new();
        for (i, text) in super::text::wrap_text(self.head, room, "")
            .into_iter()
            .enumerate()
        {
            let marker = match (i, self.status) {
                (0, Status::Failed) => Span::styled("  ✗", error()),
                (0, Status::Running) => Span::styled(format!("  {}", pulse(0)), accent()),
                (0, _) => Span::styled("  ◦", dim()),
                _ => Span::raw("   "),
            };
            rows.push(Row::marked(marker, self.fill, text, width));
        }
        for text in self.body {
            rows.push(Row::marked(Span::raw("   "), self.fill, text, width));
        }
        rows
    }

    pub(crate) fn body(mut self, body: Vec<Line<'static>>) -> Self {
        self.body = body.into_iter().map(Text::from).collect();
        self
    }

    /// The rows under the head as text, which knows where it wrapped.
    pub(crate) fn text(mut self, body: Vec<Text>) -> Self {
        self.body = body;
        self
    }

    /// The block's rows at `width` columns.
    pub(crate) fn lines(self, width: usize) -> Vec<Line<'static>> {
        self.rows(width).into_iter().map(|row| row.line).collect()
    }

    /// The block's rows at `width` columns, each with its edge and fill around its text.
    pub(crate) fn rows(self, width: usize) -> Vec<Row> {
        if self.activity {
            return self.activity_rows(width);
        }
        let inner = inner(width);
        let edge = if self.status == Status::Failed {
            Some(theme().error)
        } else {
            self.edge
        };
        let mut out = Vec::new();
        if !self.head.is_empty() {
            let mut right: Vec<Span<'static>> = Vec::new();
            if !self.facts.is_empty() {
                right.push(Span::styled(self.facts.clone(), dim()));
            }
            if let Some(status) = self.status.span() {
                if !right.is_empty() {
                    right.push(Span::raw("  "));
                }
                right.push(if edge.is_none() {
                    status.style(dim())
                } else {
                    status
                });
            }
            let mut right_width: usize = right.iter().map(|s| s.content.width()).sum();
            // The facts give way before the target does.
            if right_width + 12 > inner {
                right.retain(|s| s.content != self.facts);
                right.retain(|s| !s.content.trim().is_empty());
                right_width = right.iter().map(|s| s.content.width()).sum();
            }
            let room = match right_width {
                0 => inner,
                w => inner.saturating_sub(w + 2),
            };
            let mut head = clip_spans(self.head.clone(), room);
            let used: usize = head.iter().map(|s| s.content.width()).sum();
            if right_width > 0 {
                head.push(Span::raw(" ".repeat(inner - used - right_width)));
                head.extend(right);
            }
            out.push(Row::edged(edge, self.fill, Line::from(head).into(), width));
        }
        for text in self.body {
            out.push(Row::edged(edge, self.fill, text, width));
        }
        out
    }
}

/// The columns inside a block at `width`: after the edge, before a cell left at the right.
pub(crate) fn inner(width: usize) -> usize {
    width.saturating_sub(INSET + 1).max(8)
}

/// A row of a block: the edge, then `content`, the fill running to the right edge.
pub(crate) fn row(edge: Color, fill: Color, content: Line<'static>, width: usize) -> Line<'static> {
    Row::edged(Some(edge), fill, content.into(), width).line
}

/// Select the block's ordinary surface, preserving component fills such as diff markers.
pub(super) fn highlight(row: &mut Line<'_>, theme: Theme) {
    let Some(edge) = row.spans.first_mut().filter(|span| span.style.bg.is_some()) else {
        return;
    };
    let fill = edge.style.bg;
    edge.style.fg = Some(theme.bright);
    for span in &mut row.spans {
        if span.style.bg == fill {
            span.style.bg = Some(theme.select);
            if span.style.fg == Some(theme.select) {
                span.style.fg = Some(theme.text);
            }
        }
    }
}

/// Spans cut to `width` cells, with an ellipsis when something was cut.
pub(crate) fn clip_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|s| s.content.width()).sum();
    if total <= width {
        return spans;
    }
    let mut out = Vec::new();
    let mut used = 0;
    for span in spans {
        let w = span.content.width();
        if used + w < width {
            used += w;
            out.push(span);
            continue;
        }
        let room = width.saturating_sub(used);
        out.push(Span::styled(
            super::view::clip(&span.content, room),
            span.style,
        ));
        break;
    }
    out
}

/// A notice: rho talking to you, not the model, as grey lines at the blocks' left edge, led by `·`.
pub(crate) fn notice_rows(text: &str, width: usize) -> Vec<Row> {
    super::text::plain_text(text, width.saturating_sub(INSET + 2).max(8), dim())
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let lead = if i == 0 { "  · " } else { "    " };
            text.led(Span::styled(lead, dim())).into()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn activity_verbs_are_bold_secondary_text() {
        let action = Block::new("run", theme().text, vec![Span::raw("cargo test")])
            .quiet()
            .activity("Ran");
        assert_eq!(action.head[0].style, dim().add_modifier(Modifier::BOLD));
        assert_eq!(action.head[2].style, Style::default());
    }

    #[test]
    fn a_block_puts_its_kind_left_and_its_facts_and_status_right() {
        let block = Block::new("read", Color::Blue, vec![Span::raw("ui/a.rs · ui/b.rs")])
            .facts("2 files")
            .status(Status::Done);
        let rows = text(&block.lines(40));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0], "▎ read  ui/a.rs · ui/b.rs    2 files  ✓ ");
        assert_eq!(rows[0].width(), 40);
    }

    #[test]
    fn a_long_target_is_cut_before_the_facts_and_the_facts_before_the_status() {
        let long = "x".repeat(80);
        let rows = text(
            &Block::new("run", Color::Green, vec![Span::raw(long.clone())])
                .facts("1.4s")
                .status(Status::Done)
                .lines(40),
        );
        assert!(rows[0].ends_with("1.4s  ✓ "), "{rows:?}");
        assert!(rows[0].contains('…'));
        let rows = text(
            &Block::new("run", Color::Green, vec![Span::raw(long)])
                .facts("a long fact that does not fit")
                .status(Status::Failed)
                .lines(30),
        );
        assert!(
            rows[0].ends_with("✗ ") && !rows[0].contains("fact"),
            "{rows:?}"
        );
    }

    #[test]
    fn every_row_of_a_block_has_its_edge_and_its_fill() {
        let rows = Block::new("edit", Color::Yellow, vec![Span::raw("a.rs")])
            .body(vec![Line::raw("- old"), Line::raw("+ new")])
            .lines(20);
        assert_eq!(rows.len(), 3);
        for row in rows {
            assert_eq!(row.spans[0].content, "▎");
            assert_eq!(row.width(), 20);
        }
    }
}
