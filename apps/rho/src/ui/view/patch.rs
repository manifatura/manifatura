//! File-local comparisons. Recorded hunks take precedence over the historical patch input.

use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use crate::tools::patch::{PatchFile, PatchHunk};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::{easy::HighlightLines, parsing::SyntaxSet};
use unicode_width::UnicodeWidthStr;

use super::{Row, block, clip, theme};
use crate::ui::theme::{SYNTAX_THEMES, Theme};

const SPLIT_WIDTH: usize = 156;
static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_nonewlines);

#[derive(Clone, Debug, PartialEq)]
pub(super) struct FileEdit(PatchFile);

/// The files a call changed, and how many more its record left out.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Edits {
    pub(super) files: Vec<FileEdit>,
    pub(super) more: usize,
}

impl Edits {
    /// Takes in what the call changed after that.
    pub(super) fn extend(&mut self, later: Edits) {
        self.files.extend(later.files);
        self.more += later.more;
    }
}

/// The files of a [`KIND`](crate::tools::patch::KIND) record, and the call it belongs to.
pub(super) fn recorded(data: &serde_json::Value) -> Option<(String, Edits)> {
    let call_id = data.get("call_id")?.as_str()?.to_owned();
    let files: Vec<PatchFile> = serde_json::from_value(data.get("files")?.clone()).ok()?;
    files
        .iter()
        .all(|file| {
            file.hunks
                .iter()
                .all(|h| h.lines.iter().all(|l| l.starts_with([' ', '+', '-'])))
        })
        .then(|| {
            let more = data["more"].as_u64().unwrap_or_default();
            let edits = Edits {
                files: files.into_iter().map(FileEdit).collect(),
                more: usize::try_from(more).unwrap_or_default(),
            };
            (call_id, edits)
        })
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
    files(input).into_iter().map(|file| file.counts()).collect()
}

/// How many rows of a call's diffs show before it is opened.
const DIFF_ROWS: usize = 20;

/// The files a call changed, each under its path with its diff. Unless `open`, the diffs stop after
/// [`DIFF_ROWS`]; `more` files were changed that the record left out.
pub(super) fn rows(
    files: &[FileEdit],
    more: usize,
    failed: bool,
    width: usize,
    open: bool,
) -> Vec<Row> {
    let theme = theme();
    let gutter =
        |line: Line<'static>| Row::marked(Span::raw("   "), theme.answer, line.into(), width);
    let mut out = Vec::new();
    // Each file after the first takes a row for its path too.
    let mut room = if open { usize::MAX } else { DIFF_ROWS + 1 };
    let (mut lines, mut left_out) = (0, 0);
    for file in files {
        let body = file.body(width, theme);
        if room == 0 {
            left_out += 1;
            lines += body.iter().map(|(_, changed)| changed).sum::<usize>();
            continue;
        }
        if !out.is_empty() {
            out.push(Row::default());
        }
        out.extend(file.head(width, theme, failed));
        room -= 1;
        let shown = body.len().min(room);
        room -= shown;
        lines += body[shown..]
            .iter()
            .map(|(_, changed)| changed)
            .sum::<usize>();
        out.extend(body.into_iter().take(shown).map(|(line, _)| gutter(line)));
    }
    let mut hidden = Vec::new();
    if lines > 0 {
        hidden.push(super::counted(
            lines,
            "more changed line",
            "more changed lines",
        ));
    }
    if left_out > 0 {
        hidden.push(super::counted(left_out, "more file", "more files"));
    }
    let fold = !hidden.is_empty();
    if fold {
        let text = format!("⋯ {} · Enter shows all", hidden.join(" in "));
        out.push(gutter(Line::styled(text, super::dim())));
    }
    if more > 0 {
        let text = format!(
            "⋯ {} changed",
            super::counted(more, "other file", "other files")
        );
        out.push(gutter(Line::styled(text, super::dim())));
    }
    for row in &mut out {
        row.fold = fold;
    }
    out
}

/// The parts of a changed line that differ from the line it replaced, in bytes of each, when the two are alike
/// enough for that to say something.
fn changed_words(old: &str, new: &str) -> Option<[Vec<Range<usize>>; 2]> {
    let (a, b) = (words(old), words(new));
    let mut same = 0;
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let bytes = |words: &[(usize, &str)], range: Range<usize>| {
        let last = words[range.end - 1];
        words[range.start].0..last.0 + last.1.len()
    };
    let text = |words: &[(usize, &str)]| words.iter().map(|w| w.1.to_owned()).collect::<Vec<_>>();
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, &text(&a), &text(&b)) {
        let (from, to) = (op.old_range(), op.new_range());
        if op.tag() == similar::DiffTag::Equal {
            same += a[from].iter().map(|w| w.1.trim().len()).sum::<usize>();
            continue;
        }
        if !from.is_empty() {
            before.push(bytes(&a, from));
        }
        if !to.is_empty() {
            after.push(bytes(&b, to));
        }
    }
    let longest = old.trim().len().max(new.trim().len());
    (same * 2 >= longest).then_some([before, after])
}

/// A line as its words, runs of spaces and single other characters, each with where it starts.
fn words(line: &str) -> Vec<(usize, &str)> {
    let class = |c: char| match c {
        c if c.is_alphanumeric() || c == '_' => 0,
        c if c.is_whitespace() => 1,
        _ => 2,
    };
    let mut out = Vec::new();
    let mut start = 0;
    let mut previous = None;
    for (at, c) in line.char_indices() {
        if previous.is_some_and(|p| p != class(c) || p == 2) {
            out.push((start, &line[start..at]));
            start = at;
        }
        previous = Some(class(c));
    }
    if start < line.len() {
        out.push((start, &line[start..]));
    }
    out
}

/// One side of a diff: the line numbers and code of the old file, the new one, or both in turn.
struct Pane<'a> {
    number: Option<usize>,
    width: usize,
    digits: usize,
    theme: Theme,
    syntax: Option<HighlightLines<'a>>,
}

impl Pane<'_> {
    /// `line` with its diff prefix, the parts of it in `changed` standing out.
    fn line(&mut self, line: Option<&str>, changed: &[Range<usize>]) -> Vec<Span<'static>> {
        let Some(line) = line else {
            return vec![Span::raw(" ".repeat(self.width))];
        };
        let (sign, text) = line.split_at(1);
        let diff = self.theme.diff();
        let plain = Style::new().fg(self.theme.text).bg(self.theme.answer);
        let (marker, code, strong) = match sign {
            "+" => (diff.added.marker, diff.added.code, diff.added.changed),
            "-" => (diff.removed.marker, diff.removed.code, diff.removed.changed),
            _ => (diff.header.bg(self.theme.answer), plain, Style::new()),
        };
        let mut spans = Vec::new();
        if self.digits > 0 {
            let n = self.number.unwrap_or_default();
            spans.push(Span::styled(
                format!("{n:>width$} ", width = self.digits),
                marker,
            ));
        }
        self.number = self.number.map(|n| n.saturating_add(1));
        spans.push(Span::styled(sign.to_owned(), marker));
        let usable = self
            .width
            .saturating_sub(self.digits + usize::from(self.digits > 0) + 2);
        let text = clip(text, usable);
        spans.push(Span::styled(" ", code));
        let tokens = match self
            .syntax
            .as_mut()
            .and_then(|s| s.highlight_line(&text, &SYNTAXES).ok())
        {
            Some(tokens) => tokens
                .into_iter()
                .map(|(style, token)| (code.fg(self.theme.token_ink(style.foreground)), token))
                .collect(),
            None => vec![(code, text.as_str())],
        };
        let mut at = 0;
        for (style, token) in tokens {
            let end = at + token.len();
            // A token may be part changed: cut it where the change starts and ends.
            let mut cuts: Vec<usize> = changed
                .iter()
                .flat_map(|r| [r.start, r.end])
                .filter(|cut| (at + 1..end).contains(cut) && text.is_char_boundary(*cut))
                .chain([at, end])
                .collect();
            cuts.sort_unstable();
            cuts.dedup();
            for cut in cuts.windows(2) {
                let style = match changed.iter().any(|r| r.contains(&cut[0])) {
                    true => style.patch(strong),
                    false => style,
                };
                spans.push(Span::styled(text[cut[0]..cut[1]].to_owned(), style));
            }
            at = end;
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

    /// The file and how many lines were added and removed.
    pub(super) fn counts(&self) -> (String, usize, usize) {
        let (mut added, mut removed) = (0, 0);
        for line in self.0.hunks.iter().flat_map(|hunk| &hunk.lines) {
            added += usize::from(line.starts_with('+'));
            removed += usize::from(line.starts_with('-'));
        }
        (self.0.path.clone(), added, removed)
    }

    /// What happened to which file, and its counts.
    fn head(&self, width: usize, theme: Theme, failed: bool) -> Vec<Row> {
        let (path, added, removed) = self.counts();
        let label = match &self.0.moved_to {
            Some(to) => format!("{path} → {to}"),
            None => path,
        };
        let verb = if failed { "Attempted" } else { "Edited" };
        let mut head = vec![
            Span::styled(verb, super::dim().add_modifier(Modifier::BOLD)),
            Span::raw(format!(" {label}")),
        ];
        if added + removed > 0 {
            let diff = theme.diff();
            let ink = |style: Style| Style::new().fg(style.fg.unwrap_or(theme.text));
            head.push(Span::raw("  "));
            head.push(Span::styled(format!("+{added}"), ink(diff.added.marker)));
            head.push(Span::raw(" "));
            head.push(Span::styled(
                format!("−{removed}"),
                ink(diff.removed.marker),
            ));
        }
        crate::ui::text::wrap_text(head, block::inner(width), "")
            .into_iter()
            .map(|text| Row::marked(Span::raw(" "), theme.answer, text, width))
            .collect()
    }

    /// The diff's rows, each with how many changed lines it shows.
    fn body(&self, width: usize, theme: Theme) -> Vec<(Line<'static>, usize)> {
        let file = &self.0;
        let inner = block::inner(width);
        let available = inner.saturating_sub(block::INSET);
        let split = !file.single_side && inner >= SPLIT_WIDTH;
        let left_width = if split {
            (available - 2) / 2
        } else {
            available
        };
        let path = Path::new(file.moved_to.as_ref().unwrap_or(&file.path));
        let grammar = path
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(|ext| SYNTAXES.find_syntax_by_extension(ext))
            .zip(SYNTAX_THEMES.themes.get(theme.syntax.name()));
        // One width for the file's line numbers, so its hunks line up.
        let digits = file
            .hunks
            .iter()
            .filter_map(|hunk| {
                let start = hunk.old.max(hunk.new)?;
                Some(start.saturating_add(hunk.lines.len()).to_string().len())
            })
            .max()
            .unwrap_or(0)
            .min(left_width.saturating_sub(3));
        let mut body = Vec::new();
        for (i, hunk) in file.hunks.iter().enumerate() {
            if i > 0 {
                let gap = format!("{:>digits$}", "⋯");
                body.push((Line::styled(gap, super::dim()), 0));
            }
            let pane = |number, width| Pane {
                number,
                width,
                digits,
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
            let expanded: Vec<String> = hunk
                .lines
                .iter()
                .map(|line| line.replace('\t', "    "))
                .collect();
            let mut lines = expanded.as_slice();
            while let Some((first, tail)) = lines.split_first() {
                if first.starts_with(' ') {
                    let old = left.line(Some(first), &[]);
                    let new = right.line(Some(first), &[]);
                    body.push((side_by_side(split.then_some(old), new), 0));
                    lines = tail;
                    continue;
                }
                let deletes = lines.iter().take_while(|s| s.starts_with('-')).count();
                let (before, tail) = lines.split_at(deletes);
                let adds = tail.iter().take_while(|s| s.starts_with('+')).count();
                let (after, tail) = tail.split_at(adds);
                let changed: Vec<_> = before
                    .iter()
                    .zip(after)
                    .map(|(old, new)| changed_words(&old[1..], &new[1..]).unwrap_or_default())
                    .collect();
                let old_words = |i: usize| changed.get(i).map_or(&[][..], |[old, _]| old);
                let new_words = |i: usize| changed.get(i).map_or(&[][..], |[_, new]| new);
                if split {
                    for i in 0..before.len().max(after.len()) {
                        let (old, new) = (before.get(i), after.get(i));
                        let count = usize::from(old.is_some()) + usize::from(new.is_some());
                        let old = left.line(old.map(String::as_str), old_words(i));
                        let new = right.line(new.map(String::as_str), new_words(i));
                        body.push((side_by_side(Some(old), new), count));
                    }
                } else {
                    for (i, line) in before.iter().enumerate() {
                        body.push((left.line(Some(line), old_words(i)).into(), 1));
                    }
                    for (i, line) in after.iter().enumerate() {
                        body.push((right.line(Some(line), new_words(i)).into(), 1));
                    }
                }
                lines = tail;
            }
        }
        body
    }
}

/// The old line, when it has a side of its own, and the new one.
fn side_by_side(old: Option<Vec<Span<'static>>>, new: Vec<Span<'static>>) -> Line<'static> {
    let mut spans = old.unwrap_or_default();
    if !spans.is_empty() {
        spans.push(Span::raw("  "));
    }
    spans.extend(new);
    spans.into()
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
        let (_, edits) = recorded(&data).unwrap();
        let file = &edits.files[0];
        for name in ["charcoal", "dark", "dracula", "light", "terminal"] {
            let (theme, _) = crate::ui::theme::Themes::default()
                .resolve(Some(name))
                .unwrap();
            for width in [80u16, 160] {
                let rows: Vec<_> = file
                    .body(width.into(), theme)
                    .into_iter()
                    .map(|(line, _)| {
                        let marker = Span::raw("   ");
                        Row::marked(marker, theme.answer, line.into(), width.into()).line
                    })
                    .collect();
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
                    assert_eq!(text(4), "24 + paint(tint);");
                    assert_eq!(text(5), "24 } 25 }");
                    assert_eq!(buffer[(8, 4)].bg, theme.answer);
                    assert_eq!(buffer[(150, 4)].bg, theme.added);
                    if name == "terminal" {
                        use ratatui::style::Color;
                        assert_ne!(theme.added, theme.block);
                        let marker = rows[4].spans.iter().find(|s| s.content == "+").unwrap();
                        assert_eq!(marker.style, Style::new().fg(theme.ok).bg(theme.added));
                        assert!(
                            rows[2]
                                .spans
                                .iter()
                                .any(|s| s.content == "fn" && s.style.fg == Some(theme.agent))
                        );
                        assert!(buffer.content.iter().all(|c| !matches!(
                            c.fg,
                            Color::Rgb(..) | Color::Indexed(_)
                        ) && !matches!(
                            c.bg,
                            Color::Rgb(..) | Color::Indexed(_)
                        )));
                    }
                    if name == "dracula" {
                        assert!(rows[2].spans.iter().any(|s| s.content == "fn"
                            && s.style.fg == Some(ratatui::style::Color::Rgb(0xff, 0x79, 0xc6))));
                    }
                    if name == "charcoal" {
                        // The function declaration has a keyword, function name, plain text and line number.
                        assert!(
                            rows[2]
                                .spans
                                .iter()
                                .filter_map(|s| s.style.fg)
                                .collect::<std::collections::HashSet<_>>()
                                .len()
                                >= 4
                        );
                    }
                } else {
                    assert_eq!(text(3), "23 - let tint = theme.error;");
                    assert_eq!(text(6), "25 }");
                }
            }
        }
    }
}
