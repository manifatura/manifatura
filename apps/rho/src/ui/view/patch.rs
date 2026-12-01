//! File-local previews of the changes requested by one patch call.

use super::{Block, Line, Span, Style, Verbosity, block, clip};
use crate::ui::theme::{DiffSide, Theme};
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

fn pane(line: Option<&String>, width: usize, side: DiffSide) -> Vec<Span<'static>> {
    let Some(line) = line else {
        return vec![Span::raw(" ".repeat(width))];
    };
    // Changes stored in a hunk always start with the patch's ASCII '+' or '-'.
    let (sign, code) = line.split_at(1);
    vec![
        Span::styled(sign.to_owned(), side.marker),
        cell(code, width - 1, side.code),
    ]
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
        let diff = theme.diff();
        let added: usize = self.hunks.iter().map(|h| h.added.len()).sum();
        let removed: usize = self.hunks.iter().map(|h| h.removed.len()).sum();
        let mut target = vec![Span::raw(self.label.clone())];
        if added + removed > 0 {
            target.push(Span::styled(format!("  +{added}"), diff.added.count));
            target.push(Span::styled(format!(" −{removed}"), diff.removed.count));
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
                    cell("before", left, diff.header),
                    Span::styled(" │ ", diff.divider),
                    Span::styled("after", diff.header),
                ]));
                let rows = remaining.min(hunk.removed.len().max(hunk.added.len()));
                for i in 0..rows {
                    let mut spans = pane(hunk.removed.get(i), left, diff.removed);
                    spans.push(Span::styled(" │ ", diff.divider));
                    spans.extend(pane(hunk.added.get(i), right, diff.added));
                    body.push(Line::from(spans));
                }
                remaining -= rows;
                hidden -= rows.min(hunk.removed.len()) + rows.min(hunk.added.len());
            } else {
                for (lines, side) in [(&hunk.removed, diff.removed), (&hunk.added, diff.added)] {
                    let rows = remaining.min(lines.len());
                    body.extend(
                        lines[..rows]
                            .iter()
                            .map(|line| Line::from(pane(Some(line), inner, side))),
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
                diff.header,
            ));
        }
        Block::new("edit", theme.accent, target)
            .fill(theme.block)
            .body(body)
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
    fn diff_styles_survive_layout_and_selection_in_every_preset() {
        let file = files(
            "*** Update File: src/ui.rs\n-let title = old();\n+let title = new();\n+save(title);",
        )
        .remove(0);
        for name in ["dark", "light", "terminal"] {
            let (theme, _) = crate::ui::theme::resolve(Some(name), &Default::default()).unwrap();
            for width in [80_u16, 160] {
                for selected in [false, true] {
                    let mut rows = file
                        .block(width.into(), Verbosity::Verbose, theme)
                        .lines(width.into());
                    if selected {
                        for row in &mut rows {
                            block::highlight(row, theme);
                        }
                    }
                    let area = Rect::new(0, 0, width, rows.len() as u16);
                    let mut buffer = Buffer::empty(area);
                    Paragraph::new(rows).render(area, &mut buffer);
                    let (before, after, end_before) = if width == 80 {
                        ((2, 1), (2, 2), (78, 1))
                    } else {
                        ((2, 2), (82, 2), (78, 2))
                    };
                    for (pos, end, accent, surface) in [
                        (before, end_before, theme.error, theme.removed),
                        (after, (width - 2, after.1), theme.ok, theme.added),
                    ] {
                        let terminal = name == "terminal";
                        let code_bg = if terminal && selected {
                            theme.select
                        } else if terminal {
                            ratatui::style::Color::Reset
                        } else {
                            surface
                        };
                        assert_eq!(buffer[pos].bg, if terminal { accent } else { surface });
                        if !terminal {
                            assert_eq!(buffer[pos].fg, accent);
                        }
                        assert_eq!(buffer[(pos.0 + 1, pos.1)].fg, theme.text);
                        assert_eq!(buffer[(pos.0 + 1, pos.1)].bg, code_bg);
                        assert_eq!(buffer[end].bg, code_bg);
                    }
                    assert_eq!(buffer[before].symbol(), "-");
                    assert_eq!(buffer[after].symbol(), "+");
                    if width == 160 {
                        let neutral = if selected { theme.select } else { theme.block };
                        assert_eq!(buffer[(3, 3)].bg, neutral);
                        assert_ne!(buffer[(80, 2)].fg, buffer[(80, 2)].bg);
                    }
                }
            }
        }
    }
}
