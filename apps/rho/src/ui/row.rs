//! The two parts of a transcript row: [`Text`], a row of words that knows how it ends, and the chrome around it,
//! an edge, an inset and a fill ([`Row::edged`]). A [`Row`] keeps where its text is, so selecting and copying take
//! the text and never the chrome, and rows a line was wrapped into copy back as the one line.

use std::ops::Range;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// The edge and the space after it.
pub(crate) const INSET: usize = 2;

/// How a row of text ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Break {
    /// The line ends here.
    #[default]
    End,
    /// It goes on in the next row, wrapped at the spaces between two words.
    Space,
    /// It goes on in the next row, inside a word too long for one.
    Word,
}

impl Break {
    /// What joins this row's text to the next one's when copied.
    pub(crate) fn joint(self) -> &'static str {
        match self {
            Break::End => "\n",
            Break::Space => " ",
            Break::Word => "",
        }
    }
}

/// A row of text: `lead` columns that set it in (a list's indent, a code block's gutter), then its words.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Text {
    pub(crate) line: Line<'static>,
    pub(crate) lead: usize,
    pub(crate) ends: Break,
}

impl From<Line<'static>> for Text {
    fn from(line: Line<'static>) -> Self {
        Self {
            line,
            lead: 0,
            ends: Break::End,
        }
    }
}

impl Text {
    /// `lead` put in front, as part of the lead.
    pub(crate) fn led(mut self, lead: Span<'static>) -> Self {
        self.lead += lead.width();
        self.line.spans.insert(0, lead);
        self
    }
}

/// A row as the transcript holds it: what it draws, the columns its text takes, how the text ends, and whether it
/// belongs to a fold that opens and closes.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Row {
    pub(crate) line: Line<'static>,
    pub(crate) text: Range<usize>,
    pub(crate) ends: Break,
    pub(crate) fold: bool,
    /// Extend the background through the conversation margins.
    pub(crate) full_width: bool,
}

impl std::fmt::Display for Row {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.line.fmt(f)
    }
}

impl From<Text> for Row {
    /// Text with no chrome around it.
    fn from(text: Text) -> Self {
        let width = text.line.width();
        Self {
            text: text.lead.min(width)..width,
            ends: text.ends,
            line: text.line,
            fold: false,
            full_width: false,
        }
    }
}

impl From<Line<'static>> for Row {
    fn from(line: Line<'static>) -> Self {
        Text::from(line).into()
    }
}

impl Row {
    /// `text` with an edge (`None` leaves its column blank) and the fill behind it to `width` columns.
    pub(crate) fn edged(edge: Option<Color>, fill: Color, text: Text, width: usize) -> Self {
        let marker = match edge {
            Some(edge) => Span::styled("▎", Style::new().fg(edge)),
            None => Span::raw(" "),
        };
        Self::marked(marker, fill, text, width)
    }

    /// The gutter and its gap stay outside the selectable text, including on nested rows.
    pub(super) fn marked(marker: Span<'static>, fill: Color, text: Text, width: usize) -> Self {
        let base = Style::new().bg(fill).patch(text.line.style);
        let inset = marker.width() + 1;
        let mut spans = vec![
            marker.patch_style(Style::new().bg(fill)),
            Span::styled(" ", Style::new().bg(fill)),
        ];
        let content = text.line.width();
        let used = inset + content;
        spans.extend(
            text.line
                .spans
                .into_iter()
                .map(|span| Span::styled(span.content, base.patch(span.style))),
        );
        if used < width {
            spans.push(Span::styled(" ".repeat(width - used), base));
        }
        Self {
            line: Line::from(spans),
            text: inset + text.lead.min(content)..used,
            ends: text.ends,
            fold: false,
            full_width: false,
        }
    }
}

/// Rows that show part of something, `more` rows of it left out: what a click opens whole and closes again, and
/// what lights up under the pointer. With nothing left out, its rows are ordinary ones.
pub(crate) struct Fold {
    pub(crate) shown: Vec<Row>,
    pub(crate) more: usize,
}

impl Fold {
    pub(crate) fn rows(self) -> Vec<Row> {
        let fold = self.more > 0;
        self.shown
            .into_iter()
            .map(|row| Row { fold, ..row })
            .collect()
    }

    /// The row that says how much is left out, for a fold that shows it.
    pub(crate) fn marker(more: usize) -> Line<'static> {
        Line::styled(format!("⋯ {more} more lines"), super::theme::dim())
    }
}

/// The text of `rows`, each with the columns of it taken: a row that wrapped joins the next, and a line ends
/// where its text did.
pub(crate) fn copy<'a>(rows: impl IntoIterator<Item = (&'a Row, Range<usize>)>) -> String {
    let mut out = String::new();
    let mut joint = "";
    for (row, columns) in rows {
        out.push_str(joint);
        let selected = cells(&row.line, columns);
        if row.ends == Break::Word {
            out.push_str(&selected);
        } else {
            out.push_str(selected.trim_end_matches(' '));
        }
        joint = row.ends.joint();
    }
    out
}

/// What a line shows in `columns`, by whole graphemes: one under the start or the end of the range is in.
pub(crate) fn cells(line: &Line<'_>, columns: Range<usize>) -> String {
    graphemes(line, columns).map(|(_, symbol)| symbol).collect()
}

/// The graphemes of `line` in `columns`, with the column each starts at.
pub(crate) fn graphemes<'a>(
    line: &'a Line<'_>,
    columns: Range<usize>,
) -> impl Iterator<Item = (usize, &'a str)> {
    use unicode_width::UnicodeWidthStr;
    let mut x = 0;
    line.styled_graphemes(Style::default())
        .filter_map(move |g| {
            let start = x;
            x += g.symbol.width();
            (x > columns.start && start < columns.end).then_some((start, g.symbol))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_markers_are_outside_the_copied_range() {
        let row = Row::marked(Span::raw("  ◦"), Color::Reset, Line::raw("Read").into(), 20);
        assert_eq!(row.text, 4..8);
        assert_eq!(row.line.width(), 20);
        assert_eq!(copy([(&row, row.text.clone())]), "Read");
    }

    #[test]
    fn an_edged_row_keeps_its_text_apart_from_its_chrome() {
        let text = Text::from(Line::raw("item two")).led(Span::raw("- "));
        let row = Row::edged(Some(Color::Blue), Color::Black, text, 20);
        assert_eq!(row.line.width(), 20);
        assert_eq!(row.text, 4..12);
        assert_eq!(cells(&row.line, row.text.clone()), "item two");
    }

    #[test]
    fn wrapped_rows_copy_as_the_line_they_came_from() {
        let row = |text: &str, ends| Row {
            ends,
            ..Row::from(Line::raw(text.to_owned()))
        };
        let rows = [
            row("a line that", Break::Space),
            row("wrapped, a lo", Break::Word),
            row("ng word", Break::End),
            row("", Break::End),
            row("next", Break::End),
        ];
        let text = copy(rows.iter().map(|r| (r, r.text.clone())));
        assert_eq!(text, "a line that wrapped, a long word\n\nnext");
    }
}
