//! File-local comparisons. Recorded hunks take precedence over the historical patch input.

use std::path::Path;
use std::sync::LazyLock;

use crate::tools::patch::{PatchFile, PatchHunk};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use syntect::{easy::HighlightLines, parsing::SyntaxSet};
use unicode_width::UnicodeWidthStr;

use super::{Block, Status, block, clip};
use crate::ui::theme::{SYNTAX_THEMES, Theme};

const SPLIT_WIDTH: usize = 156;
static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_nonewlines);

#[derive(Clone, Debug, PartialEq)]
pub(super) struct FileEdit(PatchFile);

/// The files of a [`KIND`](crate::tools::patch::KIND) record, and the call it belongs to.
pub(super) fn recorded(data: &serde_json::Value) -> Option<(String, Vec<FileEdit>)> {
    let call_id = data.get("call_id")?.as_str()?.to_owned();
    let files: Vec<PatchFile> = serde_json::from_value(data.get("files")?.clone()).ok()?;
    files
        .iter()
        .all(|file| {
            file.hunks
                .iter()
                .all(|h| h.lines.iter().all(|l| l.starts_with([' ', '+', '-'])))
        })
        .then(|| (call_id, files.into_iter().map(FileEdit).collect()))
}

/// Old records only have the requested edit. Keep its literal context, without guessing offsets.
pub(super) fn files(input: &str) -> Vec<FileEdit> {
    let mut files = Vec::new();
    let mut boundary = true;
    for line in input.lines() {
        if let Some((path, single_side)) = [
            ("*** Update File: ", false),
            ("*** Add File: ", true),
            ("*** Delete File: ", true),
        ]
        .iter()
        .find_map(|(prefix, single)| line.strip_prefix(prefix).map(|path| (path, *single)))
        {
            files.push(FileEdit(PatchFile {
                path: path.to_owned(),
                moved_to: None,
                single_side,
                hunks: Vec::new(),
            }));
            boundary = true;
            continue;
        }
        let Some(FileEdit(file)) = files.last_mut() else {
            continue;
        };
        if let Some(path) = line.strip_prefix("*** Move to: ") {
            file.moved_to = Some(path.to_owned());
        } else if line.starts_with("@@") || line.starts_with("***") {
            boundary = true;
        } else if line.is_empty() || line.starts_with([' ', '-', '+']) {
            if boundary {
                file.hunks.push(PatchHunk::default());
                boundary = false;
            }
            file.hunks
                .last_mut()
                .unwrap()
                .lines
                .push(if line.is_empty() {
                    " ".into()
                } else {
                    line.into()
                });
        }
    }
    files
}

/// The files a requested patch changes, with their added and removed line counts.
pub(super) fn counts(input: &str) -> Vec<(String, usize, usize)> {
    files(input)
        .into_iter()
        .map(|FileEdit(file)| {
            let (mut added, mut removed) = (0, 0);
            for line in file.hunks.iter().flat_map(|hunk| &hunk.lines) {
                added += usize::from(line.starts_with('+'));
                removed += usize::from(line.starts_with('-'));
            }
            (file.path, added, removed)
        })
        .collect()
}

struct Pane<'a> {
    number: Option<usize>,
    width: usize,
    digits: usize,
    theme: Theme,
    syntax: Option<HighlightLines<'a>>,
}

impl Pane<'_> {
    fn line(&mut self, line: Option<&str>) -> Vec<Span<'static>> {
        let Some(line) = line else {
            return vec![Span::raw(" ".repeat(self.width))];
        };
        let (sign, text) = line.split_at(1);
        let diff = self.theme.diff();
        let (marker, code) = match sign {
            "+" => (diff.added.marker, diff.added.code),
            "-" => (diff.removed.marker, diff.removed.code),
            _ => (
                diff.header.bg(self.theme.band),
                Style::new().fg(self.theme.text).bg(self.theme.band),
            ),
        };
        let mut spans = Vec::new();
        if self.digits > 0 {
            let n = self.number.unwrap_or_default();
            spans.push(Span::styled(
                format!("{n:>width$} ", width = self.digits),
                diff.header.bg(code.bg.unwrap_or(self.theme.band)),
            ));
        }
        self.number = self.number.map(|n| n.saturating_add(1));
        spans.push(Span::styled(sign.to_owned(), marker));
        let usable = self
            .width
            .saturating_sub(self.digits + usize::from(self.digits > 0) + 2);
        let text = clip(&text.replace('\t', "    "), usable);
        spans.push(Span::styled(" ", code));
        match self
            .syntax
            .as_mut()
            .and_then(|s| s.highlight_line(&text, &SYNTAXES).ok())
        {
            Some(tokens) => spans.extend(tokens.into_iter().map(|(style, token)| {
                Span::styled(
                    token.to_owned(),
                    code.fg(self.theme.token_ink(style.foreground)),
                )
            })),
            None => spans.push(Span::styled(text.clone(), code)),
        }
        spans.push(Span::styled(
            " ".repeat(usable.saturating_sub(text.width())),
            code,
        ));
        spans
    }
}

impl FileEdit {
    pub(super) fn copy_lines(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.0.path.as_str())
            .chain(self.0.moved_to.as_deref())
            .chain(
                self.0
                    .hunks
                    .iter()
                    .flat_map(|h| h.lines.iter().map(String::as_str)),
            )
    }

    pub(super) fn block(&self, width: usize, theme: Theme, failed: bool, collapsed: bool) -> Block {
        let file = &self.0;
        let inner = block::inner(width);
        let inset = 2;
        let available = inner - inset * 2;
        let split = !file.single_side && inner >= SPLIT_WIDTH;
        let left_width = if split {
            (available - 2) / 2
        } else {
            available
        };
        let label = match &file.moved_to {
            Some(to) => format!("{} → {to}", file.path),
            None => file.path.clone(),
        };
        let path = Path::new(file.moved_to.as_ref().unwrap_or(&file.path));
        let grammar = path
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(|ext| SYNTAXES.find_syntax_by_extension(ext))
            .zip(SYNTAX_THEMES.themes.get(theme.syntax.name()));
        let mut added = 0;
        let mut removed = 0;
        for line in file.hunks.iter().flat_map(|h| &h.lines) {
            added += usize::from(line.starts_with('+'));
            removed += usize::from(line.starts_with('-'));
        }
        let verb = if failed { "Attempted" } else { "Edited" };
        let head = Block::new(
            verb,
            theme.dim.unwrap_or(theme.text),
            vec![Span::raw(label)],
        )
        .activity(verb)
        .status(if failed { Status::Failed } else { Status::Done })
        .fill(theme.answer)
        .facts(format!("+{added} −{removed}"));
        if collapsed {
            return head;
        }
        let mut body = Vec::new();
        for hunk in &file.hunks {
            body.push(Line::default());
            let digits = hunk.old.max(hunk.new).map_or(0, |start| {
                start.saturating_add(hunk.lines.len()).to_string().len()
            });
            let pane = |number, width| Pane {
                number,
                width,
                digits: digits.min(width.saturating_sub(3)),
                theme,
                syntax: grammar.map(|(syntax, colors)| HighlightLines::new(syntax, colors)),
            };
            let mut left = pane(hunk.old, left_width);
            let mut right = pane(
                hunk.new,
                if split {
                    available - left_width - 2
                } else {
                    available
                },
            );
            let mut row = |old: Option<&String>, new: Option<&String>| {
                let mut spans = Vec::new();
                if split {
                    spans.extend(left.line(old.map(String::as_str)));
                    spans.push(Span::raw("  "));
                    spans.extend(right.line(new.map(String::as_str)));
                } else if let Some(new) = new {
                    if let Some(old) = old {
                        left.line(Some(old));
                    }
                    spans.extend(right.line(Some(new)));
                } else {
                    spans.extend(left.line(old.map(String::as_str)));
                }
                body.push(Line::from(spans));
            };
            let mut lines = hunk.lines.as_slice();
            while let Some((first, tail)) = lines.split_first() {
                if first.starts_with(' ') {
                    row(Some(first), Some(first));
                    lines = tail;
                } else {
                    let deletes = lines.iter().take_while(|s| s.starts_with('-')).count();
                    let (before, tail) = lines.split_at(deletes);
                    let adds = tail.iter().take_while(|s| s.starts_with('+')).count();
                    let (after, tail) = tail.split_at(adds);
                    if split {
                        for i in 0..before.len().max(after.len()) {
                            row(before.get(i), after.get(i));
                        }
                    } else {
                        for line in before {
                            row(Some(line), None);
                        }
                        for line in after {
                            row(None, Some(line));
                        }
                    }
                    lines = tail;
                }
            }
        }
        head.body(body)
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
    use serde_json::json;

    #[test]
    fn counts_changes_across_files_moves_and_empty_hunks() {
        let input = "\
*** Begin Patch
*** Update File: before.rs
*** Move to: after.rs
@@ first
-old
+new
+extra
@@ empty
@@ last
 unchanged
-removed
*** Add File: added.rs
+one
*** Delete File: deleted.rs
*** End of Patch
";
        let previews = files(input);
        assert_eq!(previews[0].0.moved_to.as_deref(), Some("after.rs"));
        assert_eq!(
            counts(input),
            [
                ("before.rs".into(), 2, 2),
                ("added.rs".into(), 1, 0),
                ("deleted.rs".into(), 0, 0),
            ]
        );
    }

    #[test]
    fn numbered_context_realigns_after_an_insertion() {
        let data = json!({"call_id":"p","files":[{"path":"src/ui.rs","single_side":false,"hunks":[{
            "old":20,"new":20,"lines":[
                " use crate::theme::Theme;", " ", " fn draw(theme: Theme) {",
                "-    let tint = theme.error;", "+    let tint = theme.removed;",
                "+    paint(tint);", " }"
            ]
        }]}]});
        let (_, files) = recorded(&data).unwrap();
        for name in ["charcoal", "dark", "dracula", "light", "terminal"] {
            let (theme, _) = crate::ui::theme::Themes::default()
                .resolve(Some(name))
                .unwrap();
            for width in [80u16, 160] {
                let rows = files[0]
                    .block(width.into(), theme, false, false)
                    .lines(width.into());
                let area = Rect::new(0, 0, width, rows.len() as u16);
                let mut buffer = Buffer::empty(area);
                Paragraph::new(rows.clone()).render(area, &mut buffer);
                let text = |n: usize| {
                    rows[n]
                        .to_string()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                if width == 160 {
                    assert_eq!(text(6), "24 + paint(tint);");
                    assert_eq!(text(7), "24 } 25 }");
                    assert_eq!(buffer[(8, 6)].bg, theme.answer);
                    assert_eq!(buffer[(150, 6)].bg, theme.added);
                    if name == "terminal" {
                        use ratatui::style::Color;
                        assert_ne!(theme.added, theme.block);
                        let marker = rows[6].spans.iter().find(|s| s.content == "+").unwrap();
                        assert_eq!(marker.style, Style::new().fg(theme.ok).bg(theme.added));
                        assert!(
                            rows[4]
                                .spans
                                .iter()
                                .any(|s| s.content == "fn" && s.style.fg == Some(theme.agent))
                        );
                        // Inspect the diff body; the generic block header uses the active UI theme.
                        assert!(
                            buffer.content[usize::from(width)..]
                                .iter()
                                .all(|c| !matches!(c.fg, Color::Rgb(..) | Color::Indexed(_))
                                    && !matches!(c.bg, Color::Rgb(..) | Color::Indexed(_)))
                        );
                    }
                    if name == "dracula" {
                        assert!(rows[4].spans.iter().any(|s| s.content == "fn"
                            && s.style.fg == Some(ratatui::style::Color::Rgb(0xff, 0x79, 0xc6))));
                    }
                    if name == "charcoal" {
                        // The function declaration has a keyword, function name, plain text and line number.
                        assert!(
                            rows[4]
                                .spans
                                .iter()
                                .filter_map(|s| s.style.fg)
                                .collect::<std::collections::HashSet<_>>()
                                .len()
                                >= 4
                        );
                    }
                } else {
                    assert_eq!(text(5), "23 - let tint = theme.error;");
                    assert_eq!(text(8), "25 }");
                }
            }
        }
    }
}
