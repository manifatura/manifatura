//! What rho did between two messages, as one row: `Read 6 files · searched 4 times · memento context, read ×4`.
//! Opened it lists the calls in the order made, thoughts among them, and each of those opens to its result.
//!
//! The transcript keeps every call as an item of its own, behind an [`Item::Work`] that stands for the run of items
//! after it that [join](Item::joins). So a command that ends later joins the run it started in.

use std::collections::BTreeSet;

use ratatui::style::Modifier;
use serde_json::Value;

use super::*;

/// The items of the run that starts at the front of `items`, without the headers of runs that became part of it.
fn steps(items: &[Item]) -> impl Iterator<Item = &Item> {
    items
        .iter()
        .take_while(|item| item.joins())
        .filter(|item| !matches!(item, Item::Work))
}

/// Whether the run is a single call, which opens straight to its result.
pub(crate) fn lone(items: &[Item]) -> bool {
    steps(items).take(2).count() == 1
}

/// The row that stands for the run at the front of `items`; nothing for thoughts alone.
pub(crate) fn head(items: &[Item], width: usize, open: bool) -> Vec<Row> {
    let calls: Vec<&ToolOutput> = steps(items)
        .filter_map(|item| match item {
            Item::Tool(tool) => Some(&**tool),
            _ => None,
        })
        .collect();
    if calls.is_empty() {
        return Vec::new();
    }
    let strong = dim().add_modifier(Modifier::BOLD);
    let text = match calls.as_slice() {
        [call] => named(call),
        calls => summary(calls),
    };
    let spans = text
        .into_iter()
        .map(|(part, bold)| Span::styled(part, if bold { strong } else { dim() }))
        .collect();
    let (marker, room) = match open {
        true => ("  ▾", block::inner(width) - block::INSET),
        false => (" ", block::inner(width)),
    };
    let mut rows = vec![Row::default()];
    rows.extend(marked(
        marker,
        super::super::text::wrap_text(spans, room, ""),
        width,
    ));
    if open && lone(items) {
        rows.extend(result_rows(calls[0], "   ", width));
    }
    rows
}

/// A step of an open run: what kind it is, what it acted on and what came of it, then its result when it is open.
pub(crate) fn step(item: &Item, labels: usize, width: usize, open: bool) -> Vec<Row> {
    let (name, target, facts) = match item {
        Item::Tool(tool) => {
            let (label, target) = tool.label();
            (label.to_owned(), target, tool.facts().0)
        }
        Item::Reasoning { text, seconds } => {
            let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            let first = first.trim().trim_matches('*').to_owned();
            let time = seconds.map(duration).unwrap_or_default();
            (
                "thought".to_owned(),
                vec![Span::styled(first, text_style())],
                time,
            )
        }
        _ => return Vec::new(),
    };
    let marker = if open { "    ▾" } else { "     " };
    let room = block::inner(width).saturating_sub(2 * block::INSET);
    let mut spans = vec![Span::styled(format!("{name:<labels$}  "), dim())];
    let used = labels.max(name.width()) + 2;
    let tail = if facts.is_empty() {
        0
    } else {
        facts.width() + 2
    };
    spans.extend(block::clip_spans(target, room.saturating_sub(used + tail)));
    if tail > 0 {
        spans.push(Span::styled(format!("  {facts}"), dim()));
    }
    let line = Line::from(block::clip_spans(spans, room));
    let mut rows = marked(marker, vec![line.into()], width);
    if open {
        rows.extend(match item {
            Item::Tool(tool) => result_rows(tool, "       ", width),
            Item::Reasoning { text, .. } => {
                let room = block::inner(width).saturating_sub(3 * block::INSET);
                marked("       ", plain_text(text.trim(), room, dim()), width)
            }
            _ => Vec::new(),
        });
    }
    rows
}

/// How wide the names of the steps are in the run at the front of `items`.
pub(crate) fn labels(items: &[Item]) -> usize {
    const WIDEST: usize = 16;
    steps(items)
        .map(|item| match item {
            Item::Tool(tool) => tool.label().0.width(),
            _ => "thought".len(),
        })
        .max()
        .unwrap_or_default()
        .min(WIDEST)
}

/// What `c` copies of the run at the front of `items`: what each call acted on.
pub(crate) fn copy(items: &[Item]) -> String {
    steps(items)
        .filter_map(|item| match item {
            Item::Tool(tool) => Some(tool.summary.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn text_style() -> Style {
    super::super::theme::text()
}

/// Rows under `marker`, which only the first shows; all of them open and close what they belong to.
fn marked(marker: &'static str, texts: Vec<Text>, width: usize) -> Vec<Row> {
    let blank = " ".repeat(marker.width());
    texts
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let marker = match i {
                0 => Span::styled(marker, dim()),
                _ => Span::raw(blank.clone()),
            };
            Row {
                fold: true,
                ..Row::marked(marker, theme().answer, text, width)
            }
        })
        .collect()
}

fn result_rows(tool: &ToolOutput, gutter: &'static str, width: usize) -> Vec<Row> {
    let room = width.saturating_sub(gutter.len() + 2).max(8);
    let lines = tool.result(room).into_iter().map(Text::from).collect();
    marked(gutter, lines, width)
}

/// One call, named in full.
fn named(call: &ToolOutput) -> Vec<(String, bool)> {
    let (verb, target) = call.act();
    let mut out = vec![(verb, true)];
    if !target.is_empty() {
        out.push((" ".into(), false));
    }
    out.extend(target.into_iter().map(|span| (span.content.into(), false)));
    if call.missed() {
        out.push(("  not found".into(), false));
    }
    let time = call.time();
    if !time.is_empty() {
        out.push((format!("  {time}"), false));
    }
    out
}

/// Several calls: reads, searches and commands counted; the others by name, so what may have changed something
/// is there to see. The parts that are `true` stand out.
fn summary(calls: &[&ToolOutput]) -> Vec<(String, bool)> {
    let mut read = BTreeSet::new();
    let mut missing = BTreeSet::new();
    let mut searches = 0;
    let mut commands = Vec::new();
    // A server's tools, or a tool on its own, in the order first called, each with how often.
    let mut others: Vec<(&str, Vec<(&str, usize)>)> = Vec::new();
    for call in calls {
        match ToolKind::of(&call.name) {
            ToolKind::Read if call.missed() => {
                missing.insert(&call.summary);
            }
            ToolKind::Read => {
                read.insert(&call.summary);
            }
            ToolKind::Grep | ToolKind::Glob => searches += 1,
            ToolKind::Exec => commands.push(&call.summary),
            _ => {
                let (group, tool) = mcp_name(&call.name).unwrap_or((call.name.as_str(), ""));
                let at = others.iter().position(|(name, _)| *name == group);
                let at = at.unwrap_or_else(|| {
                    others.push((group, Vec::new()));
                    others.len() - 1
                });
                match others[at].1.iter_mut().find(|(name, _)| *name == tool) {
                    Some((_, count)) => *count += 1,
                    None => others[at].1.push((tool, 1)),
                }
            }
        }
    }
    let counted = |verb: &str, n: usize, one: &str, many: &str| {
        let noun = if n == 1 { one } else { many };
        vec![
            (verb.to_owned(), false),
            (n.to_string(), true),
            (format!(" {noun}"), false),
        ]
    };
    let mut parts = Vec::new();
    if !read.is_empty() {
        parts.push(counted("read ", read.len(), "file", "files"));
    }
    if !missing.is_empty() {
        parts.push(vec![
            (missing.len().to_string(), true),
            (" not found".into(), false),
        ]);
    }
    match searches {
        0 => {}
        1 => parts.push(vec![("searched ".into(), false), ("once".into(), true)]),
        n => parts.push(counted("searched ", n, "time", "times")),
    }
    match commands.as_slice() {
        [] => {}
        [one] => parts.push(vec![(format!("ran {}", clip(one, 60)), false)]),
        many => parts.push(counted("ran ", many.len(), "command", "commands")),
    }
    let starts_with_ours = !parts.is_empty();
    for (group, tools) in others {
        let times = |name: &str, count: usize| match count {
            1 => name.to_owned(),
            n => format!("{name} ×{n}"),
        };
        let tools: Vec<String> = tools.iter().map(|(name, n)| times(name, *n)).collect();
        let tools = tools.join(", ");
        let gap = if tools.is_empty() || tools.starts_with(' ') {
            ""
        } else {
            " "
        };
        parts.push(vec![
            (group.to_owned(), true),
            (format!("{gap}{tools}"), false),
        ]);
    }
    // A sentence starts with a capital; a server or a tool keeps its name.
    if starts_with_ours && let Some((first, _)) = parts[0].first_mut() {
        first[..1].make_ascii_uppercase();
    }
    let mut out = Vec::new();
    for (i, part) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push((" · ".into(), false));
        }
        out.extend(part);
    }
    out
}

/// A JSON object as rows, a field each, with the line breaks its strings have; `None` for anything else.
pub(super) fn fields(output: &str, room: usize) -> Option<Vec<Line<'static>>> {
    const KEYS: usize = 16;
    let output = output.trim();
    if !output.starts_with('{') {
        return None;
    }
    let Value::Object(fields) = serde_json::from_str(output).ok()? else {
        return None;
    };
    let keys = fields.keys().map(|key| key.width()).max()?.min(KEYS);
    let mut out = Vec::new();
    for (key, value) in &fields {
        // A long name takes a row of its own.
        let beside = key.width() <= KEYS && room > keys + 2 + 20;
        let indent = if beside { keys + 2 } else { 2 };
        if !beside {
            out.push(Line::styled(clip(key, room), dim()));
        }
        let mut name = beside.then(|| format!("{key:<keys$}  "));
        for line in plain(value_text(value).trim_end(), room - indent, text_style()) {
            let lead = name.take().unwrap_or_else(|| " ".repeat(indent));
            let mut spans = vec![Span::styled(lead, dim())];
            spans.extend(line.spans.into_iter().map(|s| s.patch_style(text_style())));
            out.push(spans.into());
        }
        if let Some(name) = name {
            out.push(Line::styled(name, dim()));
        }
    }
    Some(out)
}

/// A field's value as text: a string as it is, a flat object as `from 64, to 86`, a flat list with commas, and
/// anything deeper as JSON.
fn value_text(value: &Value) -> String {
    let scalar = |value: &Value| match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(_) | Value::Object(_) => None,
        other => Some(other.to_string()),
    };
    let flat = match value {
        Value::Array(values) => values.iter().map(scalar).collect::<Option<Vec<_>>>(),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| Some(format!("{key} {}", scalar(value)?)))
            .collect(),
        value => return scalar(value).unwrap_or_default(),
    };
    match flat {
        Some(parts) if parts.iter().all(|part| !part.contains('\n')) => parts.join(", "),
        _ => serde_json::to_string_pretty(value).unwrap_or_default(),
    }
}
