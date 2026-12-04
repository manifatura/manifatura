//! The palette: the one list every choice in rho is made from. Each picker (sessions, models, servers, skills,
//! tasks, rewind, commands, keys) keeps its own state and keys, and draws through here, so every list reads the
//! same: a search line with its scope and how many match, column names, rows as one-line blocks, the selected
//! row's detail, and one line of keys. Typing always searches; the matched letters are underlined. Every list shows
//! in the command bar at the top of the screen.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::block;
use super::theme::{dim, theme};
use super::view::clip;

/// How well `query` matches `text`, and where in `text` its letters are; `None` when it does not match. An
/// empty query matches everything.
pub(crate) fn find(query: &str, text: &str) -> Option<(u32, Vec<u32>)> {
    if query.trim().is_empty() {
        return Some((0, Vec::new()));
    }
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut matcher = Matcher::new(Config::DEFAULT);
    let mut buf = Vec::new();
    let mut hits = Vec::new();
    let score = pattern.indices(Utf32Str::new(text, &mut buf), &mut matcher, &mut hits)?;
    hits.sort_unstable();
    hits.dedup();
    Some((score, hits))
}

/// The rows of `texts` that `query` matches, best first; all of them, in order, when nothing is typed. Each with
/// where its name (the text before the first tab) matched.
pub(crate) fn search(query: &str, texts: &[String]) -> Vec<(usize, Vec<u32>)> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<(usize, u32, Vec<u32>)> = texts
        .iter()
        .enumerate()
        .filter_map(|(i, text)| {
            let (name, rest) = text.split_once('\t').unwrap_or((text, ""));
            // The name matches loosely, letter by letter; the rest only by whole words typed.
            if let Some((score, hits)) = find(query, name) {
                return Some((i, score + 1000, hits));
            }
            let rest = rest.to_lowercase();
            (words.iter().all(|w| rest.contains(w))).then(|| (i, 0, Vec::new()))
        })
        .collect();
    if !query.trim().is_empty() {
        found.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    }
    found.into_iter().map(|(i, _, hits)| (i, hits)).collect()
}

/// One row: a mark (state), its name, what follows the name, and facts on the right.
#[derive(Clone, Debug, Default)]
pub(crate) struct Row {
    pub(crate) group: Option<String>,
    pub(crate) mark: Option<Span<'static>>,
    pub(crate) name: String,
    /// Where the search matched the name, by character.
    pub(crate) hits: Vec<u32>,
    pub(crate) rest: Vec<Span<'static>>,
    pub(crate) facts: String,
}

/// A fixed-width field followed by the gap before the next column.
pub(crate) fn field(text: &str, width: usize) -> String {
    let mut text = clip(text, width);
    text.push_str(&" ".repeat(width - text.width() + 2));
    text
}

/// Column labels use the same edge, mark, name field and right inset as the rows.
pub(crate) fn header(
    name: &str,
    name_width: usize,
    rest: &str,
    facts: &str,
    width: usize,
) -> String {
    let left = format!("    {}{rest}", field(name, name_width));
    if facts.is_empty() {
        return clip(&left, width);
    }
    let end = width.saturating_sub(1 + facts.width());
    let left = clip(&left, end.saturating_sub(2));
    format!("{left}{}{facts}", " ".repeat(end - left.width()))
}

/// A list to draw.
pub(crate) struct List<'a> {
    /// The scope, as the chip on the search line: `sessions`, `models`.
    pub(crate) scope: &'a str,
    /// What is typed, and whether this list searches at all (an approval does not).
    pub(crate) query: &'a str,
    pub(crate) searches: bool,
    /// Right of the search line: `3 of 5 · this directory`.
    pub(crate) reach: String,
    /// Column names, laid out to match the rows; none when rows are just names.
    pub(crate) header: Option<String>,
    pub(crate) rows: &'a [Row],
    pub(crate) selected: usize,
    /// How wide the names are laid out.
    pub(crate) name_width: usize,
    /// The selected row in full, under the list.
    pub(crate) detail: Vec<Line<'static>>,
    /// The key line, `(key, what it does)`, in the order move · change · act · other · Esc.
    pub(crate) keys: &'a [(&'a str, &'a str)],
    /// What an empty list says.
    pub(crate) empty: String,
}

impl List<'_> {
    /// The list's rows at `width`, no more than `height`, the selected row always among them.
    pub(crate) fn lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        self.layout(width, height).0
    }

    /// The lines, and which line each row shown is on (line, row), for clicks.
    pub(crate) fn layout(
        &self,
        width: usize,
        height: usize,
    ) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
        let mut top = Vec::new();
        top.push(self.search_line(width));
        if let Some(header) = &self.header
            && !self.rows.is_empty()
            && height >= 4
        {
            top.push(Line::styled(
                clip(header, width),
                dim().add_modifier(Modifier::BOLD),
            ));
        }
        let mut bottom = Vec::new();
        for detail in self
            .detail
            .iter()
            .take(height.saturating_sub(top.len() + 2))
        {
            let mut detail = detail.clone();
            detail.spans.insert(0, Span::raw("   "));
            detail.spans = block::clip_spans(detail.spans, width);
            bottom.push(detail);
        }
        bottom.push(keys(self.keys, width));

        // The rows, with their group headers, as many as fit around the selected one.
        let room = height.saturating_sub(top.len() + bottom.len()).max(1);
        let mut body: Vec<(Option<usize>, Line<'static>)> = Vec::new();
        let mut group: Option<&str> = None;
        for (i, row) in self.rows.iter().enumerate() {
            if let Some(name) = row.group.as_deref()
                && group != Some(name)
            {
                group = Some(name);
                body.push((
                    None,
                    Line::styled(
                        format!("   {}", name.to_uppercase()),
                        dim().add_modifier(Modifier::BOLD),
                    ),
                ));
            }
            body.push((Some(i), self.row(row, i == self.selected, width)));
        }
        if body.is_empty() {
            body.push((None, Line::styled(format!("   {}", self.empty), dim())));
        }
        let at = body
            .iter()
            .position(|(i, _)| *i == Some(self.selected))
            .unwrap_or(0);
        let first = first_shown(at, room);
        let mut out = top;
        let mut placed = Vec::new();
        for (row, line) in body.into_iter().skip(first).take(room) {
            if let Some(row) = row {
                placed.push((out.len(), row));
            }
            out.push(line);
        }
        // The list fills the bar, its keys at the bottom wherever the rows end.
        let pad = height.saturating_sub(out.len() + bottom.len());
        out.extend(std::iter::repeat_n(Line::default(), pad));
        out.extend(bottom);
        (out, placed)
    }

    /// `⌕ [scope] query▏ … reach`.
    fn search_line(&self, width: usize) -> Line<'static> {
        let theme = theme();
        let chip = Style::new()
            .fg(theme.bright)
            .bg(theme.select)
            .add_modifier(Modifier::BOLD);
        // The command so far, a token for each step (`connect › OpenAI`), then what is typed.
        let mut spans = vec![Span::styled(
            " › ",
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        )];
        for step in self.scope.split(" › ").filter(|s| !s.is_empty()) {
            spans.push(Span::styled(format!(" {step} "), chip));
            spans.push(Span::raw(" "));
        }
        if self.searches {
            spans.push(Span::styled(
                self.query.to_owned(),
                Style::new().fg(theme.bright),
            ));
            spans.push(Span::styled(" ", Style::new().bg(theme.text)));
        }
        if self.searches && self.query.is_empty() {
            spans.push(Span::styled(" type to search", dim()));
        }
        let used: usize = spans.iter().map(|s| s.content.width()).sum();
        let reach = clip(&self.reach, width.saturating_sub(used + 2));
        let gap = width.saturating_sub(used + reach.width() + 1);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(reach, dim()));
        Line::from(spans)
    }

    fn row(&self, row: &Row, selected: bool, width: usize) -> Line<'static> {
        line(row, selected, self.name_width, width)
    }
}

/// A row: a one-line block, its edge and fill rho's when it is the one selected, its name laid out `name_width`
/// wide.
pub(crate) fn line(row: &Row, selected: bool, name_width: usize, width: usize) -> Line<'static> {
    {
        let theme = theme();
        let (edge, fill) = match selected {
            true => (theme.accent, theme.select),
            false => (theme.rule, theme.block),
        };
        let inner = block::inner(width);
        let mut spans: Vec<Span<'static>> = Vec::new();
        spans.push(row.mark.clone().unwrap_or_else(|| Span::raw(" ")));
        spans.push(Span::raw(" "));
        let name_style = match selected {
            true => Style::new().fg(theme.bright).add_modifier(Modifier::BOLD),
            false => Style::new().fg(theme.bright),
        };
        let name = clip(&row.name, name_width);
        let hit = Style::new()
            .fg(theme.accent)
            .add_modifier(Modifier::UNDERLINED);
        let mut start = 0;
        for glyph in Span::raw(&name).styled_graphemes(name_style) {
            let end = start + glyph.symbol.chars().count() as u32;
            let style = match row.hits.iter().any(|i| (start..end).contains(i)) {
                true => name_style.patch(hit),
                false => name_style,
            };
            spans.push(Span::styled(glyph.symbol.to_owned(), style));
            start = end;
        }
        spans.push(Span::raw(
            " ".repeat(name_width.saturating_sub(name.width()) + 2),
        ));
        spans.extend(row.rest.iter().cloned());
        let facts = clip(&row.facts, inner / 2);
        let room = if facts.is_empty() {
            inner
        } else {
            inner.saturating_sub(facts.width() + 2)
        };
        let mut spans = block::clip_spans(spans, room);
        if !facts.is_empty() {
            let used: usize = spans.iter().map(|s| s.content.width()).sum();
            spans.push(Span::raw(" ".repeat(inner - used - facts.width())));
            // On the selected row's fill, grey could be the fill's own colour.
            let style = if selected {
                Style::new().fg(theme.text)
            } else {
                dim()
            };
            spans.push(Span::styled(facts, style));
        }
        block::row(edge, fill, Line::from(spans), width)
    }
}

/// The key line: each key bright, what it does grey.
pub(crate) fn keys(keys: &[(&str, &str)], width: usize) -> Line<'static> {
    let theme = theme();
    let mut spans = vec![Span::raw("   ")];
    for (i, (key, what)) in keys.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", dim()));
        }
        spans.push(Span::styled(
            (*key).to_owned(),
            Style::new().fg(theme.bright),
        ));
        spans.push(Span::styled(format!(" {what}"), dim()));
    }
    Line::from(block::clip_spans(spans, width))
}

/// The first of a list's rows to show, so that row `at` is in `room` rows: the list scrolls only as far as it.
pub(crate) fn first_shown(at: usize, room: usize) -> usize {
    (at + 1).saturating_sub(room)
}

/// What typing does to a palette's search: a character goes in, Backspace takes the last out. Whether the key
/// was for the search.
/// A picker's search, and the row it has selected among the rows the search finds.
#[derive(Clone, Debug, Default)]
pub(crate) struct Search {
    pub(crate) query: String,
    pub(crate) selected: usize,
}

/// What [`Search::key`] made of a key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Nav {
    /// Handled: the selection moved or the search changed.
    Done,
    /// The picker closes.
    Close,
    /// One of the picker's own keys.
    Other,
}

impl Search {
    /// The keys every picker shares: Ctrl-C closes, Esc clears the search and then closes, ↑↓ move among `rows`,
    /// and typing searches, from the top.
    pub(crate) fn key(&mut self, key: &crossterm::event::KeyEvent, rows: usize) -> Nav {
        use crossterm::event::{KeyCode, KeyModifiers};
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => Nav::Close,
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.selected = 0;
                Nav::Done
            }
            KeyCode::Esc => Nav::Close,
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                Nav::Done
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(rows.saturating_sub(1));
                Nav::Done
            }
            _ if typed(&mut self.query, key) => {
                self.selected = 0;
                Nav::Done
            }
            _ => Nav::Other,
        }
    }
}

pub(crate) fn typed(query: &mut String, key: &crossterm::event::KeyEvent) -> bool {
    use crossterm::event::{KeyCode, KeyModifiers};
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(c) if plain => {
            query.push(c);
            true
        }
        KeyCode::Backspace if !query.is_empty() => {
            query.pop();
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_shares_the_keys_every_picker_has() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = KeyEvent::from;
        let mut search = Search::default();
        assert_eq!(search.key(&key(KeyCode::Down), 3), Nav::Done);
        assert_eq!(search.key(&key(KeyCode::Down), 3), Nav::Done);
        assert_eq!(search.key(&key(KeyCode::Down), 3), Nav::Done);
        assert_eq!(search.selected, 2, "stops at the last row");
        assert_eq!(search.key(&key(KeyCode::Char('g')), 3), Nav::Done);
        assert_eq!((search.query.as_str(), search.selected), ("g", 0));
        assert_eq!(search.key(&key(KeyCode::Enter), 3), Nav::Other);
        assert_eq!(search.key(&key(KeyCode::Esc), 3), Nav::Done, "clears first");
        assert!(search.query.is_empty());
        assert_eq!(search.key(&key(KeyCode::Esc), 3), Nav::Close);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(search.key(&ctrl_c, 3), Nav::Close);
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(search.key(&ctrl_d, 3), Nav::Other, "the picker's own");
    }

    #[test]
    fn search_puts_the_best_match_first_and_says_where_the_name_matched() {
        let texts = vec![
            "Explain rho mechanics".to_owned(),
            "Explain repository simply\tELI5 this repository".to_owned(),
            "Fix the build\tthe report says".to_owned(),
        ];
        let found = search("repo", &texts);
        assert_eq!(found[0].0, 1);
        assert_eq!(found[0].1, [8, 9, 10, 11]);
        // The rest of a row matches by the word typed, after the names that match.
        assert_eq!(found[1], (2, Vec::new()));
        assert!(found.iter().all(|(i, _)| *i != 0));
        // Nothing typed: every row, in order.
        let all: Vec<usize> = search("", &texts).into_iter().map(|(i, _)| i).collect();
        assert_eq!(all, [0, 1, 2]);
    }

    #[test]
    fn the_selected_row_stays_in_view_with_its_group() {
        let rows: Vec<Row> = (0..10)
            .map(|i| Row {
                group: Some(if i < 5 { "first" } else { "second" }.into()),
                name: format!("row {i}"),
                ..Row::default()
            })
            .collect();
        let list = List {
            scope: "test",
            query: "",
            searches: true,
            reach: "10".into(),
            header: None,
            rows: &rows,
            selected: 8,
            name_width: 10,
            detail: vec![],
            keys: &[("Esc", "close")],
            empty: "nothing".into(),
        };
        let lines: Vec<String> = list.lines(40, 6).iter().map(Line::to_string).collect();
        assert_eq!(lines.len(), 6);
        assert!(lines[0].contains("test") && lines[0].ends_with("10"));
        assert!(lines.iter().any(|l| l.contains("row 8")));
        assert!(lines[5].contains("Esc close"));
    }
}
