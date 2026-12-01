//! File-local previews of the changes requested by one patch call.

use super::{Block, Color, Line, Span, Style, Verbosity, block, clip, dim, error, ok};
use crate::ui::theme::Theme;
use unicode_width::UnicodeWidthStr;

const PREVIEW_ROWS: usize = 4;
const SPLIT_WIDTH: usize = 156;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct FileEdit {
    label: String,
    hunks: Vec<Hunk>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Hunk {
    removed: Vec<String>,
    added: Vec<String>,
}

pub(super) fn files(patch: &str) -> Vec<FileEdit> {
    let mut files = Vec::new();
    let mut starts_hunk = true;
    for line in patch.lines() {
        let label = line
            .strip_prefix("*** Update File: ")
            .map(str::to_owned)
            .or_else(|| {
                line.strip_prefix("*** Add File: ")
                    .map(|p| format!("new {p}"))
            })
            .or_else(|| {
                line.strip_prefix("*** Delete File: ")
                    .map(|p| format!("deleted {p}"))
            });
        if let Some(label) = label {
            files.push(FileEdit {
                label,
                hunks: Vec::new(),
            });
            starts_hunk = true;
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if let Some(path) = line.strip_prefix("*** Move to: ") {
            file.label.push_str(&format!(" → {path}"));
        }
        if !line.starts_with(['+', '-']) {
            starts_hunk = true;
            continue;
        }
        if starts_hunk
            || (line.starts_with('-') && file.hunks.last().is_some_and(|h| !h.added.is_empty()))
        {
            file.hunks.push(Hunk::default());
            starts_hunk = false;
        }
        let hunk = file.hunks.last_mut().expect("a change starts a hunk");
        if line.starts_with('+') {
            hunk.added.push(line.to_owned());
        } else {
            hunk.removed.push(line.to_owned());
        }
    }
    files
}

fn cell(text: &str, width: usize, style: Style) -> Span<'static> {
    let mut text = clip(&text.replace('\t', "    "), width);
    text.push_str(&" ".repeat(width.saturating_sub(text.width())));
    Span::styled(text, style)
}

fn diff_style(ink: Color, fill: Color) -> Style {
    // The terminal palette uses the same red and green for its markers and its fills.
    let ink = match fill {
        Color::Red | Color::Green if ink == fill => Color::Black,
        _ => ink,
    };
    Style::new().fg(ink).bg(fill)
}

impl FileEdit {
    pub(super) fn copy_lines(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.label.as_str()).chain(
            self.hunks
                .iter()
                .flat_map(|hunk| hunk.removed.iter().chain(&hunk.added).map(String::as_str)),
        )
    }

    pub(super) fn block(&self, width: usize, verbosity: Verbosity, theme: Theme) -> Block {
        let inner = block::inner(width);
        let left = inner.saturating_sub(3) / 2;
        let minus = diff_style(theme.error, theme.removed);
        let plus = diff_style(theme.ok, theme.added);
        let added: usize = self.hunks.iter().map(|h| h.added.len()).sum();
        let removed: usize = self.hunks.iter().map(|h| h.removed.len()).sum();
        let mut target = vec![Span::raw(self.label.clone())];
        if added + removed > 0 {
            target.push(Span::styled(format!("  +{added}"), ok()));
            target.push(Span::styled(format!(" −{removed}"), error()));
        }
        let mut remaining = match verbosity {
            Verbosity::Verbose => usize::MAX,
            _ => PREVIEW_ROWS,
        };
        let mut hidden = added + removed;
        let mut body = Vec::new();
        for hunk in &self.hunks {
            if remaining == 0 {
                break;
            }
            if inner >= SPLIT_WIDTH && !hunk.removed.is_empty() && !hunk.added.is_empty() {
                let right = inner - left - 3;
                body.push(Line::from(vec![
                    cell("before", left, dim()),
                    Span::styled(" │ after", dim()),
                ]));
                let rows = remaining.min(hunk.removed.len().max(hunk.added.len()));
                for i in 0..rows {
                    let pane = |lines: &[String], width, style| match lines.get(i) {
                        Some(line) => cell(line, width, style),
                        None => Span::raw(" ".repeat(width)),
                    };
                    body.push(Line::from(vec![
                        pane(&hunk.removed, left, minus),
                        Span::styled(" │ ", dim()),
                        pane(&hunk.added, right, plus),
                    ]));
                }
                remaining -= rows;
                hidden -= rows.min(hunk.removed.len()) + rows.min(hunk.added.len());
            } else {
                for (lines, style) in [(&hunk.removed, minus), (&hunk.added, plus)] {
                    let rows = remaining.min(lines.len());
                    body.extend(
                        lines[..rows]
                            .iter()
                            .map(|line| Line::from(cell(line, inner, style))),
                    );
                    remaining -= rows;
                    hidden -= rows;
                }
            }
        }
        if hidden > 0 {
            let noun = if hidden == 1 { "line" } else { "lines" };
            body.push(Line::styled(
                format!("⋯ {hidden} more changed {noun}"),
                dim(),
            ));
        }
        Block::new("edit", theme.accent, target).body(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        widgets::{Paragraph, Widget},
    };

    #[test]
    fn terminal_diff_paints_text_and_padding_in_both_layouts() {
        let (theme, _) = crate::ui::theme::resolve(Some("terminal"), &Default::default()).unwrap();
        let file = files("*** Update File: a\n-old\n+new\n+extra").remove(0);
        for width in [80_u16, 160] {
            let rows = file
                .block(width.into(), Verbosity::Verbose, theme)
                .lines(width.into());
            let area = Rect::new(0, 0, width, rows.len() as u16);
            let mut buffer = Buffer::empty(area);
            Paragraph::new(rows).render(area, &mut buffer);
            let (before, after, end_before) = if width == 80 {
                ((2, 1), (2, 2), (78, 1))
            } else {
                ((2, 2), (82, 2), (78, 2))
            };
            for (pos, bg) in [
                (before, Color::Red),
                (end_before, Color::Red),
                (after, Color::Green),
                ((width - 2, after.1), Color::Green),
            ] {
                assert_eq!(buffer[pos].bg, bg);
                assert_ne!(buffer[pos].fg, bg);
            }
            assert_eq!(buffer[before].symbol(), "-");
            assert_eq!(buffer[after].symbol(), "+");
        }
    }
}
