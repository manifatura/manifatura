//! Wrapping styled text to lines of a known count, which writing into the terminal's scrollback needs, and
//! markdown through `tui-markdown`.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use tui_markdown::{AlertKind, Options, StyleSheet};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::row::{Break, Text};
use super::theme;

/// Wraps spans to `width` columns, breaking at spaces and splitting words longer than a line. `indent` starts
/// each continuation line.
pub(crate) fn wrap(spans: Vec<Span<'static>>, width: usize, indent: &str) -> Vec<Line<'static>> {
    lines(wrap_text(spans, width, indent))
}

/// [`wrap`], each row saying how it ends and how much of it is the continuation's indent.
pub(crate) fn wrap_text(spans: Vec<Span<'static>>, width: usize, indent: &str) -> Vec<Text> {
    let width = width.max(1);
    let indent = if indent.width() < width { indent } else { "" };
    let indent_width = indent.width();
    let mut lines = Vec::new();
    let mut line: Vec<Span<'static>> = Vec::new();
    let mut column = 0;
    let mut lead = 0;
    let mut new_line =
        |line: &mut Vec<Span<'static>>, column: &mut usize, lead: &mut usize, ends| {
            lines.push(Text {
                line: tidy(std::mem::take(line)),
                lead: *lead,
                ends,
            });
            line.push(Span::raw(indent.to_owned()));
            *column = indent_width;
            *lead = indent_width;
        };
    for span in spans {
        let style = span.style;
        for token in tokens(&span.content) {
            let token_width = token.width();
            if column + token_width <= width {
                column += token_width;
                line.push(Span::styled(token, style));
            } else if token.starts_with(' ') {
                // A break: the spaces go.
                new_line(&mut line, &mut column, &mut lead, Break::Space);
            } else if token_width <= width - indent_width && column > indent_width {
                new_line(&mut line, &mut column, &mut lead, Break::Space);
                column += token_width;
                line.push(Span::styled(token, style));
            } else {
                // A word longer than a line is split.
                let mut piece = String::new();
                for c in token.chars() {
                    let c_width = c.width().unwrap_or(0);
                    if column + c_width > width {
                        line.push(Span::styled(std::mem::take(&mut piece), style));
                        new_line(&mut line, &mut column, &mut lead, Break::Word);
                    }
                    piece.push(c);
                    column += c_width;
                }
                line.push(Span::styled(piece, style));
            }
        }
    }
    lines.push(Text {
        line: tidy(line),
        lead,
        ends: Break::End,
    });
    lines
}

/// The lines of rows of text.
pub(crate) fn lines(text: Vec<Text>) -> Vec<Line<'static>> {
    text.into_iter().map(|t| t.line).collect()
}

/// Runs of spaces and runs of everything else, alternating.
fn tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut space = None;
    for c in text.chars() {
        let is_space = c == ' ';
        match out.last_mut() {
            Some(token) if space == Some(is_space) => token.push(c),
            _ => out.push(c.to_string()),
        }
        space = Some(is_space);
    }
    out
}

/// Drops empty spans and trailing spaces, and merges neighbours of the same style.
fn tidy(spans: Vec<Span<'static>>) -> Line<'static> {
    let mut out: Vec<Span<'static>> = Vec::new();
    for span in spans.into_iter().filter(|s| !s.content.is_empty()) {
        match out.last_mut() {
            Some(last) if last.style == span.style => {
                last.content = format!("{}{}", last.content, span.content).into()
            }
            _ => out.push(span),
        }
    }
    while let Some(last) = out.last_mut() {
        let trimmed = last.content.trim_end().to_owned();
        if trimmed.is_empty() {
            out.pop();
        } else {
            last.content = trimmed.into();
            break;
        }
    }
    Line::from(out)
}

/// Plain text in one style, wrapped, each of its lines on its own.
pub(crate) fn plain(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    lines(plain_text(text, width, style))
}

/// [`plain`] as rows of text.
pub(crate) fn plain_text(text: &str, width: usize, style: Style) -> Vec<Text> {
    text.split('\n')
        .flat_map(|line| wrap_text(vec![Span::styled(line.to_owned(), style)], width, ""))
        .collect()
}

#[derive(Clone)]
struct ChatMarkdown;

impl StyleSheet for ChatMarkdown {
    fn heading(&self, level: u8) -> Style {
        let heading = theme::bright().add_modifier(Modifier::BOLD);
        match level {
            1 => heading.add_modifier(Modifier::UNDERLINED),
            2 => heading,
            _ => heading.add_modifier(Modifier::ITALIC),
        }
    }

    fn list_marker(&self) -> Style {
        theme::dim()
    }

    fn link(&self) -> Style {
        theme::fg(theme::theme().accent).add_modifier(Modifier::UNDERLINED)
    }

    fn table_header(&self) -> Style {
        theme::bright().add_modifier(Modifier::BOLD)
    }

    fn table_border(&self) -> Style {
        theme::dim()
    }

    fn alert(&self, kind: AlertKind) -> Style {
        match kind {
            AlertKind::Caution => theme::error(),
            AlertKind::Warning => theme::warn(),
            _ => theme::info(),
        }
    }

    fn math_inline(&self) -> Style {
        theme::text().add_modifier(Modifier::ITALIC)
    }

    fn math_display(&self) -> Style {
        theme::text()
    }

    fn metadata_block(&self) -> Style {
        theme::dim()
    }

    fn heading_meta(&self) -> Style {
        theme::dim()
    }

    fn html(&self) -> Style {
        theme::dim()
    }

    fn footnote_ref(&self) -> Style {
        theme::dim().add_modifier(Modifier::ITALIC)
    }

    fn footnote_def(&self) -> Style {
        theme::dim()
    }

    fn image_alt(&self) -> Style {
        theme::dim().add_modifier(Modifier::ITALIC)
    }

    fn heading_marker(&self, _level: u8) -> &str {
        ""
    }

    fn code(&self) -> Style {
        // Keep code at normal intensity. The explicit modifier also distinguishes
        // code blocks from alerts and quotes when the palette shares an ink.
        theme::fg(theme::theme().code).remove_modifier(Modifier::DIM)
    }

    fn code_block_fence(&self) -> &str {
        ""
    }

    fn blockquote(&self) -> Style {
        theme::dim()
    }
}

/// Markdown as wrapped lines: headings, lists, quotes, code and inline styles, as `tui-markdown` renders them.
pub(crate) fn markdown(text: &str, width: usize) -> Vec<Line<'static>> {
    lines(markdown_text(text, width))
}

/// [`markdown`] as rows of text: a code block's gutter and a list's continuation indent are their lead.
pub(crate) fn markdown_text(text: &str, width: usize) -> Vec<Text> {
    let options = Options::new(ChatMarkdown)
        .table_width(width.min(u16::MAX as usize) as u16)
        .table_row_dividers(true);
    let rendered = tui_markdown::from_str_with_options(text, &options);
    let mut out = Vec::new();
    for line in rendered.lines {
        let mut spans: Vec<Span<'static>> = line
            .spans
            .into_iter()
            .map(|span| Span::styled(span.content.into_owned(), line.style.patch(span.style)))
            .collect();
        // The renderer styles the whole line for a block, and just the span for inline code.
        if line.style == ChatMarkdown.code() && width >= 3 {
            for row in wrap_text(spans, width - 2, "") {
                out.push(row.led(Span::styled("│ ", theme::dim())));
            }
            continue;
        }
        // tui-markdown emits a separate, unstyled span for unordered markers, including
        // nesting spaces and any checkbox. Only change that span, never the item's words.
        let indent = spans.first_mut().map_or(String::new(), |s| {
            let marker = s.content.trim_start_matches(' ');
            if s.style == Style::default() && matches!(marker, "- " | "- [ ] " | "- [x] ") {
                s.content = s.content.replacen('-', "•", 1).into();
                s.style = theme::dim();
                return " ".repeat(s.width());
            }
            if s.style == ChatMarkdown.list_marker() && marker.ends_with(". ") {
                return " ".repeat(s.width());
            }
            let lead = s.content.len() - s.content.trim_start_matches([' ', '>', '•']).len();
            " ".repeat(s.content[..lead].width())
        });
        out.extend(wrap_text(spans, width, &indent));
    }
    out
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
    fn bullets_keep_nested_and_task_continuations_aligned() {
        let rows = markdown_text("- Parent\n  - **Child** wraps\n- [x] Task wraps", 12);
        assert_eq!(rows[0].line.spans[0].style, theme::dim());
        assert_eq!(rows[2].lead, 6);
        assert_eq!(rows[4].lead, 6);
        assert_eq!(
            text(&lines(rows)),
            [
                "• Parent",
                "    • Child",
                "      wraps",
                "• [x] Task",
                "      wraps"
            ]
        );
        assert_eq!(text(&markdown("~~~\n- literal\n~~~", 20)), ["│ - literal"]);
        assert_eq!(text(&markdown("-42 degrees", 7)), ["-42", "degrees"]);
    }

    #[test]
    fn headings_and_inline_details_use_the_palette() {
        let rows = markdown("# Title\n\n## Section\n\n### Detail\n\n10. `file`", 40);
        let mut lines = rows.iter().filter(|line| line.width() > 0);
        for extra in [Modifier::UNDERLINED, Modifier::empty(), Modifier::ITALIC] {
            let style = lines.next().unwrap().spans[0].style;
            assert_eq!(style, theme::bright().add_modifier(Modifier::BOLD | extra));
        }
        let item = lines.next().unwrap();
        assert_eq!(item.spans[0].style, theme::dim());
        assert_eq!(item.spans[1].style.fg, Some(theme::theme().code));
    }

    #[test]
    fn words_wrap_at_spaces_and_long_ones_split() {
        let lines = wrap(vec![Span::raw("the quick brown fox")], 10, "  ");
        assert_eq!(text(&lines), ["the quick", "  brown", "  fox"]);
        let lines = wrap(vec![Span::raw("abcdefghijkl")], 8, "");
        assert_eq!(text(&lines), ["abcdefgh", "ijkl"]);
    }

    #[test]
    fn fenced_code_keeps_its_indent_and_wraps_inside_the_gutter() {
        let lines = markdown("```rs\n    count += 1;\n```", 12);
        let rows = text(&lines);
        assert!(rows.contains(&"│     count".to_owned()), "{rows:?}");
        assert!(
            rows.iter()
                .all(|row| row.starts_with("│ ") && row.width() <= 12),
            "{rows:?}"
        );
        assert_eq!(text(&markdown("Use `count`.", 20)), ["Use count."]);
        assert_eq!(text(&markdown("# Heading", 20)), ["Heading"]);
    }

    #[test]
    fn ordered_list_continuations_align_with_the_first_word() {
        assert_eq!(
            text(&markdown("10. **First** word on another line", 15)),
            ["10. First word", "    on another", "    line"]
        );
    }

    #[test]
    fn prose_takes_the_whole_width() {
        for (width, expected) in [(80, 80), (120, 120), (160, 160), (220, 220)] {
            assert_eq!(markdown(&"x".repeat(240), width)[0].width(), expected);
        }
        assert_eq!(
            markdown(&format!("```\n{}\n```", "x".repeat(140)), 160).len(),
            1
        );
    }

    #[test]
    fn wide_answers_keep_prose_code_and_tables_at_pane_width() {
        let long = "x".repeat(130);
        let source = format!("{long}\n\n```\n{long}\n```\n\n| header |\n| --- |\n| {long} |");
        let rows = text(&crate::ui::view::Item::answer(&source).lines(160));
        assert!(
            rows.iter()
                .any(|row| row.trim_end() == format!("  rho  {long}"))
        );
        assert!(
            rows.iter()
                .any(|row| row.trim_end() == format!("       │ {long}"))
        );
        assert!(
            rows.iter()
                .any(|row| row.contains(&long) && row.trim_end().ends_with('│'))
        );
    }

    #[test]
    fn alerts_do_not_inherit_the_code_gutter() {
        let rows = text(&markdown("> [!NOTE]\n> hello", 40));
        assert!(rows.iter().any(|row| row.contains("hello")));
        assert!(!rows.iter().any(|row| row.starts_with('│')), "{rows:?}");
    }

    #[test]
    fn table_headers_and_borders_follow_the_theme() {
        let table = markdown("| File |\n| --- |\n| main.rs |", 30);
        assert_eq!(table[0].spans[0].style, theme::dim());
        let header = table[1]
            .spans
            .iter()
            .find(|s| s.content.contains("File"))
            .unwrap();
        assert_eq!(header.style, theme::bright().add_modifier(Modifier::BOLD));
    }

    #[test]
    fn table_dividers_separate_rows_without_splitting_wrapped_cells() {
        let table = "| Issue | Why it matters |\n| --- | --- |\n\
                     | [First issue](https://example.org/issues/123) | Check the release notes before publishing. |\n\
                     | Second issue | Done. |";
        for (width, max_width) in [(40, 40), (120, 120), (200, 200)] {
            let rows = text(&markdown(table, width));
            let second = rows
                .iter()
                .position(|row| row.contains("Second issue"))
                .unwrap();
            assert!(rows[second - 1].starts_with('├'), "{rows:?}");
            assert_eq!(rows.iter().filter(|row| row.starts_with('├')).count(), 2);
            assert!(rows.iter().all(|row| row.width() <= max_width));
            if width == 40 {
                assert!(second > 5, "the first issue should wrap: {rows:?}");
            }
        }
    }

    #[test]
    fn markdown_keeps_its_words() {
        let lines = markdown("# Title\n\nSome **bold** text and `code`.", 40);
        let all = text(&lines).join("\n");
        assert!(
            all.contains("Title") && all.contains("bold") && all.contains("code"),
            "{all}"
        );
    }
}
