//! What the screen shows of a session: finished items, retained in the transcript, and the
//! live part (the reply as it streams, the tools running) redrawn below them. It is fed manifatura's session
//! events only.
//!
//! What rho does between two messages is one quiet row ([`work`]), which opens to its calls. What you would want to
//! see without asking has rows of its own: a failure, an edit with its diff, a plan, a subagent, and a command still
//! running. There is one level of detail; more is a matter of opening.

mod exec;
mod patch;
pub(crate) mod plan;
#[cfg(test)]
mod preview;
mod tool;
pub(super) mod work;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use manifatura::{Content, Error, Event, Message, Phase, Role};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use self::exec::{exec_exit, exec_facts, exec_lines, exec_session, exec_tail};
pub(crate) use self::tool::ToolKind;
use super::block::{self, Block, Status};
use super::row::{Break, Fold, Row, Text};
use super::tasks::duration;
use super::text::{markdown, markdown_text, plain, plain_text};
pub(crate) use super::theme::{accent, dim};
use super::theme::{bright, theme};

/// The user band has its own padding. Give a new reply after work another
/// clear row, both while streaming and when replaying the conversation.
pub(super) fn reply_gap(previous: &[Item]) -> bool {
    // Thoughts with no call beside them show nothing.
    let shown = previous
        .iter()
        .rfind(|item| !matches!(item, Item::Reasoning { .. } | Item::Work));
    matches!(
        shown,
        Some(Item::Tool(_) | Item::Update { .. } | Item::Notice(..))
    )
}

/// A finished piece of the transcript.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Item {
    User(String),
    /// A paragraph of an update rho gives while it works, a line led by `ρ` outside any block. `opens` marks a
    /// message's first.
    Update {
        text: String,
        opens: bool,
    },
    /// A paragraph of an answer: the paragraphs of one message make one block, which `opens`.
    Answer {
        text: String,
        opens: bool,
    },
    /// Reasoning, whole, with how long it went on when that is known. It shows among the calls it came between.
    Reasoning {
        text: String,
        seconds: Option<u64>,
    },
    /// The calls and thoughts after it, as one row ([`work`]).
    Work,
    Tool(Arc<ToolOutput>),
    Notice(Level, String),
    /// What a turn came to, under it: its model, time, speed and cost.
    Facts(String),
}

impl Item {
    /// The answer, or a paragraph of it.
    #[cfg(test)]
    pub(crate) fn answer(text: &str) -> Self {
        Item::Answer {
            text: text.into(),
            opens: true,
        }
    }

    /// A paragraph of a reply: an update while rho works, or its answer.
    fn reply(text: &str, update: bool, opens: bool) -> Self {
        let text = text.to_owned();
        match update {
            true => Item::Update { text, opens },
            false => Item::Answer { text, opens },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Info,
    Warn,
    Error,
}

pub(super) fn user_message_style() -> Style {
    let theme = theme();
    Style::new().fg(theme.text).bg(theme.band)
}

pub(super) const PROMPT_PADDING: u16 = 1;
pub(super) const PROMPT_TAB: usize = 4;

pub(super) fn prompt_marker() -> Span<'static> {
    Span::styled("›", accent())
}

/// Leave two cells for the chevron and one at the right edge.
pub(super) fn prompt_text_width(width: usize) -> usize {
    width.saturating_sub(block::INSET + 1).max(1)
}

/// Match the editor's WrapMode::Glyph, including wide characters and tab stops.
/// Stop at the visible limit when only measuring the dock.
pub(super) fn prompt_rows(line: &str, columns: usize, limit: usize) -> Vec<Text> {
    use ratatui::buffer::CellWidth;
    let mut rows = Vec::new();
    let mut part = String::new();
    let mut used = 0;
    // Ratatui filters control characters out of styled graphemes. Keep tabs
    // explicit so their stops are measured from the start of each visual row.
    for chunk in line.split_inclusive('\t') {
        let span = Span::raw(chunk.trim_end_matches('\t'));
        let symbols = span.styled_graphemes(Style::default()).map(|g| g.symbol);
        for symbol in symbols.chain(chunk.ends_with('\t').then_some("\t")) {
            let tab = symbol == "\t";
            let mut cells = if tab {
                PROMPT_TAB - used % PROMPT_TAB
            } else {
                symbol
                    .chars()
                    .map(|c| usize::from(c.encode_utf8(&mut [0; 4]).cell_width()))
                    .sum()
            };
            if !part.is_empty() && used + cells > columns {
                rows.push(Text {
                    line: Line::raw(std::mem::take(&mut part)),
                    ends: Break::Word,
                    lead: 0,
                });
                if rows.len() == limit {
                    return rows;
                }
                used = 0;
                if tab {
                    cells = PROMPT_TAB;
                }
            }
            if tab {
                part.extend(std::iter::repeat_n(' ', cells));
            } else {
                part.push_str(symbol);
            }
            used += cells;
        }
    }
    rows.push(Line::raw(part).into());
    rows
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ToolOutput {
    /// The tool, or for a task the subagent.
    name: String,
    summary: String,
    /// Where a search or find looked: its path, and the files it kept to.
    scope: String,
    output: String,
    is_error: bool,
    /// For a subagent: whether it is one, its tool calls as the transcript names them, and how long it took.
    subagent: bool,
    children: Vec<String>,
    seconds: Option<u64>,
    /// Lines shown under the call: a patch's changes, a plan's steps.
    details: Details,
    /// The files a command changed.
    edits: patch::Edits,
    /// Original exec call id, shared by in-place updates to a background command.
    command_id: Option<String>,
    command_started: Option<Instant>,
    /// Last output available when a background exit arrives before its final poll.
    exit_tail: Vec<String>,
}

/// How many of a running subagent's latest calls show under it.
const LIVE_CHILDREN: usize = 3;

#[derive(Clone, Debug, Default, PartialEq)]
enum Details {
    #[default]
    None,
    Patch(Vec<patch::FileEdit>),
    Stdin {
        session: u32,
        wait: bool,
    },
    Plan(Vec<plan::Step>),
}

/// How many lines of one call's output show when it is opened; a read of a large file stops there.
const FULL_LINES: usize = 200;

impl ToolOutput {
    /// A read of a file that isn't there: a miss while looking around, not a failure.
    fn missed(&self) -> bool {
        self.name == "read" && self.is_error && self.output.starts_with("file not found")
    }

    /// What opening the call shows: a command's output, a result's fields, or its lines, cut to `FULL_LINES`.
    fn result(&self, inner: usize) -> Vec<Line<'static>> {
        let style = super::theme::text();
        let mut out = if ToolKind::of(&self.name).command() && self.output.contains("Output:\n") {
            exec_lines(&self.output)
                .iter()
                .flat_map(|line| plain(line, inner, style))
                .collect()
        } else {
            work::fields(&self.output, inner).unwrap_or_else(|| {
                let text = self.output.replace('\t', "    ");
                // Past the limit there is nothing to lay out.
                text.trim_end()
                    .lines()
                    .take(FULL_LINES + 1)
                    .flat_map(|line| plain(line, inner, style))
                    .chain(
                        text.trim_end()
                            .lines()
                            .skip(FULL_LINES + 1)
                            .map(|_| Line::default()),
                    )
                    .collect()
            })
        };
        if out.is_empty() {
            out.push(Line::styled("no output", dim()));
        }
        if out.len() > FULL_LINES {
            let more = out.len() - FULL_LINES;
            out.truncate(FULL_LINES);
            out.push(Fold::marker(more));
        }
        out
    }

    /// What the call did, as a row of its own says it: a verb, a server or a tool, and what it acted on.
    fn act(&self) -> (String, Vec<Span<'static>>) {
        let target = |text: &str| match text {
            "" => Vec::new(),
            text => vec![Span::raw(text.to_owned())],
        };
        if self.subagent {
            return (self.name.clone(), target(&self.summary));
        }
        if let Some((server, tool)) = mcp_name(&self.name) {
            let text = format!("{tool} {}", self.summary);
            return (server.to_owned(), target(text.trim_end()));
        }
        let kind = ToolKind::of(&self.name);
        let spans = match (kind, &self.details) {
            (ToolKind::Plan, Details::Plan(steps)) => {
                let done = steps
                    .iter()
                    .filter(|step| step.status == plan::Status::Completed)
                    .count();
                target(&format!("{done} of {} steps", steps.len()))
            }
            (ToolKind::Grep | ToolKind::Glob, _) => {
                let mut spans = target("for ");
                spans.extend(pattern_spans(&self.summary, &self.scope));
                spans
            }
            _ => target(&self.summary),
        };
        let verb = kind.done().or(kind.title()).unwrap_or(&self.name);
        (verb.to_owned(), spans)
    }

    /// The call as a step of the work it was part of: its kind, and what it acted on.
    fn label(&self) -> (&str, Vec<Span<'static>>) {
        let tone = super::theme::text();
        if let Some((server, tool)) = mcp_name(&self.name) {
            let target = format!("{tool} {}", self.summary);
            return (
                server,
                vec![Span::styled(target.trim_end().to_owned(), tone)],
            );
        }
        let kind = ToolKind::of(&self.name);
        let target = match kind {
            ToolKind::Grep | ToolKind::Glob => pattern_spans(&self.summary, &self.scope),
            _ => vec![Span::raw(self.summary.clone())],
        };
        (
            kind.word().unwrap_or(&self.name),
            target
                .into_iter()
                .map(|span| Span::styled(span.content, tone.patch(span.style)))
                .collect(),
        )
    }

    /// Whether the call is part of the work around it, rather than something to see on its own.
    fn joins(&self) -> bool {
        if self.is_error {
            return self.missed();
        }
        !self.subagent
            && self.edits.files.is_empty()
            && !self.running()
            && !self.facts().1
            && !matches!(
                ToolKind::of(&self.name),
                ToolKind::Patch | ToolKind::Plan | ToolKind::Stdin
            )
    }

    /// The command it left running is over.
    fn ended(&mut self) {
        // The time so far was only until rho stopped waiting on it.
        self.seconds = self
            .command_started
            .take()
            .map(|start| start.elapsed().as_secs());
    }

    /// A command still running, in the background of what rho does next.
    fn running(&self) -> bool {
        !self.is_error && (self.command_started.is_some() || self.background())
    }

    /// The call in rows of its own; `open`, with all that came of it.
    fn rows(&self, width: usize, open: bool) -> Vec<Row> {
        let patch = match &self.details {
            Details::Patch(files) => files.as_slice(),
            _ => &[],
        };
        let mut out = Vec::new();
        if patch.is_empty() || self.is_error {
            let (rows, more) = if self.running() {
                self.running_rows(width, open, 0)
            } else {
                self.block(width, open)
            };
            out.extend(Fold { shown: rows, more }.rows());
        }
        out.extend(patch::rows(patch, 0, self.is_error, width, open));
        let edits = &self.edits;
        out.extend(patch::rows(&edits.files, edits.more, false, width, open));
        out
    }

    /// A command still running: how long it has, and the last it said.
    fn running_rows(&self, width: usize, open: bool, tick: usize) -> (Vec<Row>, usize) {
        let facts = [
            exec_session(&self.output).map(|id| format!("task {id}")),
            self.command_started
                .map(|start| duration(start.elapsed().as_secs())),
        ];
        let facts: Vec<String> = facts.into_iter().flatten().collect();
        let mut under = vec![format!("$ {}", self.summary)];
        under.extend(exec_tail(&self.output).pop());
        let mut rows = running_rows("Running", &facts.join(" · "), &under, width, tick);
        let more = exec_lines(&self.output).len();
        if open {
            let inner = block::inner(width) - block::INSET;
            let gutter = |line: Line<'static>| {
                Row::marked(Span::raw("   "), theme().answer, line.into(), width)
            };
            rows.truncate(2);
            rows.extend(self.result(inner).into_iter().map(gutter));
        }
        (rows, more)
    }

    /// The call as a block: what it did on its first row, what came of it under; and how many rows of what came
    /// of it the block leaves out, which opening it shows.
    fn block(&self, width: usize, open: bool) -> (Vec<Row>, usize) {
        let (verb, target) = self.act();
        let (facts, failed) = self.facts();
        let failed = self.is_error || failed;
        let inner = block::inner(width) - block::INSET;
        let mut body = Vec::new();
        let mut more = 0;
        match ToolKind::of(&self.name) {
            _ if self.subagent => {
                if open {
                    for call in &self.children {
                        body.extend(plain(&format!("· {call}"), inner, dim()));
                    }
                }
                let report = markdown(self.output.trim(), inner);
                let shown = if open { report.len() } else { REPORT_LINES };
                let hidden = report.len().saturating_sub(shown);
                body.extend(report.into_iter().take(shown));
                if hidden > 0 {
                    body.push(Fold::marker(hidden));
                }
                more = hidden + if open { 0 } else { self.children.len() };
            }
            ToolKind::Plan if !self.is_error => {
                if let Details::Plan(steps) = &self.details {
                    for step in steps {
                        let (text, style) = step.row();
                        body.extend(plain(&text, inner, style));
                    }
                }
            }
            _ if open => body = self.result(inner),
            kind if kind.command() => {
                if failed {
                    let mut tail = if self.exit_tail.is_empty() {
                        exec_tail(&self.output)
                    } else {
                        self.exit_tail.clone()
                    };
                    if tail.is_empty() && self.is_error {
                        tail.extend(
                            self.output
                                .lines()
                                .filter(|l| !l.is_empty())
                                .take(TAIL_LINES)
                                .map(str::to_owned),
                        );
                    }
                    for line in tail {
                        body.push(Line::styled(clip(&line, inner), super::theme::text()));
                    }
                }
                more = self.result(inner).len().saturating_sub(body.len());
            }
            _ => {
                let first = self.output.lines().find(|l| !l.trim().is_empty());
                body.extend(plain(
                    first.unwrap_or("failed"),
                    inner,
                    super::theme::text(),
                ));
                more = self.result(inner).len().saturating_sub(body.len());
            }
        }
        let rows = Block::new(&verb, theme().text, target)
            .facts(facts)
            .status(if failed { Status::Failed } else { Status::Done })
            .body(body)
            .activity()
            .rows(width);
        (rows, more)
    }

    /// Whether the call left a command running in the background.
    fn background(&self) -> bool {
        ToolKind::of(&self.name).command() && exec_session(&self.output).is_some()
    }

    /// The facts on the block's first row, and whether they say it failed (a command's exit code): what it came to,
    /// then how long it ran when that was a second or more.
    fn facts(&self) -> (String, bool) {
        let (facts, failed) = self.outcome_facts();
        (join(facts, &self.time()), failed)
    }

    /// How long the call ran, when that was a second or more.
    fn time(&self) -> String {
        self.seconds
            .filter(|s| *s >= 1 && !self.subagent)
            .map(duration)
            .unwrap_or_default()
    }

    /// What the call came to, for its block's first row, and whether that says it failed.
    fn outcome_facts(&self) -> (String, bool) {
        if self.subagent {
            // A replayed subagent may not know its calls.
            let calls = match self.children.len() {
                0 => String::new(),
                n => counted(n, "call", "calls"),
            };
            let time = self.seconds.map(duration).unwrap_or_default();
            let facts = match calls.is_empty() {
                true => time,
                false => join(calls, &time),
            };
            return (facts, false);
        }
        if self.missed() {
            return ("not found".into(), false);
        }
        if self.is_error {
            return (String::new(), false);
        }
        match ToolKind::of(&self.name) {
            kind if kind.command() => return exec_facts(&self.output),
            ToolKind::Patch | ToolKind::Plan => return (String::new(), false),
            _ => {}
        }
        // What an MCP result comes to is for its reader; its size says nothing.
        if mcp_name(&self.name).is_some() {
            return (String::new(), false);
        }
        let lines = self.output.lines().filter(|l| !l.trim().is_empty());
        (count(&self.name, lines.count()), false)
    }
}

/// How many lines of a subagent's report show before it is opened.
const REPORT_LINES: usize = 3;

/// Something under way: what, for how long, and what about it under that, a line each.
fn running_rows(what: &str, facts: &str, under: &[String], width: usize, tick: usize) -> Vec<Row> {
    let fill = theme().answer;
    let inner = block::inner(width);
    let mut head = vec![Span::styled(
        what.to_owned(),
        bright().add_modifier(Modifier::BOLD),
    )];
    if !facts.is_empty() {
        head.push(Span::styled(format!(" · {facts}"), dim()));
    }
    let head = Line::from(block::clip_spans(head, inner));
    let mut out = vec![Row::marked(
        Span::styled(block::pulse(tick), accent()),
        fill,
        head.into(),
        width,
    )];
    for (i, line) in under.iter().enumerate() {
        let line = Line::styled(clip(line, inner - block::INSET), dim());
        let marker = Span::styled(if i == 0 { "  └" } else { "   " }, dim());
        out.push(Row::marked(marker, fill, line.into(), width));
    }
    out
}

/// A count of a look's results: `871 lines`, `5 matches`, `15 paths`.
fn count(name: &str, n: usize) -> String {
    let (one, many) = ToolKind::of(name).units();
    counted(n, one, many)
}

/// `1 file`, `2 searches`: a count and its noun.
pub(crate) fn counted(n: usize, one: &str, many: &str) -> String {
    match n {
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

/// Where a search or find looked, as its row says after `in`: `apps/rho/src`, `apps/rho/src (*.rs)`.
pub(crate) fn tool_scope(name: &str, input: &Value) -> String {
    if !matches!(name, "grep" | "glob") {
        return String::new();
    }
    let path = input["path"].as_str().unwrap_or_default();
    match input["glob"].as_str() {
        Some(glob) if path.is_empty() => format!("({glob})"),
        Some(glob) => format!("{path} ({glob})"),
        None => path.to_owned(),
    }
}

/// A search's pattern, its runs of spaces made one, then where it looked.
fn pattern_spans(pattern: &str, scope: &str) -> Vec<Span<'static>> {
    let pattern = pattern.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = vec![Span::raw(pattern)];
    if !scope.is_empty() {
        out.push(Span::styled(format!("  in {scope}"), dim()));
    }
    out
}

/// How many of a command's last lines of output show under it.
pub(super) const TAIL_LINES: usize = 3;

/// `head · tail`, or `head` alone.
fn join(head: String, tail: &str) -> String {
    match (head.as_str(), tail) {
        (_, "") => head,
        ("", tail) => tail.to_owned(),
        _ => format!("{head} · {tail}"),
    }
}

/// Lines to show under a call, from its input: a patch's changed lines, a plan's steps.
fn tool_details(name: &str, input: &Value) -> Details {
    match name {
        "write_stdin" => input["session_id"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map_or(Details::None, |session| Details::Stdin {
                session,
                wait: input["chars"].as_str().unwrap_or("").is_empty(),
            }),
        "apply_patch" => Details::Patch(patch::files(input["input"].as_str().unwrap_or_default())),
        "update_plan" => Details::Plan(plan::steps(input)),
        _ => Details::None,
    }
}

/// Label each assistant message once. The label and continuation indent stay outside copied text.
fn reply_rows(text: &str, opens: bool, width: usize) -> Vec<Row> {
    let theme = theme();
    let room = block::inner(width);
    (!opens)
        .then(Text::default)
        .into_iter()
        .chain(markdown_text(text, room))
        .enumerate()
        .map(|(i, mut text)| {
            let marker = if opens && i == 0 {
                Span::styled("ρ", accent())
            } else {
                Span::raw(" ")
            };
            text.line.style = Style::new().fg(theme.text).patch(text.line.style);
            Row::marked(marker, theme.answer, text, width)
        })
        .collect()
}

impl Item {
    pub(super) fn command_id(&self) -> Option<&str> {
        match self {
            Item::Tool(tool) => tool.command_id.as_deref(),
            _ => None,
        }
    }

    /// Only the heading of a running command changes between events.
    pub(super) fn timed_command_head(&self, width: usize, tick: usize) -> Option<Line<'static>> {
        let Item::Tool(tool) = self else { return None };
        tool.command_started?;
        let (rows, _) = tool.running_rows(width, false, tick);
        Some(rows.into_iter().next()?.line)
    }

    /// Whether it is part of the run of work around it, which one row stands for.
    pub(super) fn joins(&self) -> bool {
        match self {
            Item::Work | Item::Reasoning { .. } => true,
            Item::Tool(tool) => tool.joins(),
            _ => false,
        }
    }

    /// Whether it may start such a run: it is part of one now, or will be once its command ends well.
    pub(super) fn may_join(&self) -> bool {
        self.joins() || matches!(self, Item::Tool(tool) if tool.running())
    }

    /// Whether it is a plan's block, which a later one in the same turn replaces.
    pub(crate) fn is_plan(&self) -> bool {
        matches!(self, Item::Tool(tool) if tool.name == "update_plan" && !tool.is_error)
    }

    /// Whether Alt-↑↓ stops on it: a block, not an update, a notice or the rest of the answer.
    pub(crate) fn selectable(&self) -> bool {
        match self {
            Item::User(_) | Item::Reasoning { .. } | Item::Tool(_) | Item::Work => true,
            Item::Answer { opens, .. } => *opens,
            _ => false,
        }
    }

    /// The item opened in place: a call with all that came of it.
    #[cfg(test)]
    pub(crate) fn open_lines(&self, width: usize) -> Vec<Line<'static>> {
        self.open_rows(width)
            .into_iter()
            .map(|row| row.line)
            .collect()
    }

    /// The item opened in place, as the transcript holds its rows: a call with all that came of it.
    pub(crate) fn open_rows(&self, width: usize) -> Vec<Row> {
        match self {
            Item::Tool(tool) => {
                let mut out = vec![Row::default()];
                out.extend(tool.rows(width, true));
                out
            }
            other => other.rows(width),
        }
    }

    /// What `c` copies of it: a command, a patch, a report, your message, the answer's text.
    pub(crate) fn copy_text(&self) -> String {
        match self {
            Item::User(text)
            | Item::Update { text, .. }
            | Item::Answer { text, .. }
            | Item::Reasoning { text, .. } => text.clone(),
            Item::Tool(tool) => match tool.name.as_str() {
                "exec_command" => tool.summary.clone(),
                "apply_patch" => match &tool.details {
                    Details::Patch(files) => files
                        .iter()
                        .flat_map(patch::FileEdit::copy_lines)
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                },
                _ => tool.output.trim().to_owned(),
            },
            _ => String::new(),
        }
    }

    /// What it is, for a line that names it: `the run block`.
    pub(crate) fn kind(&self) -> String {
        match self {
            Item::User(_) => "your message".into(),
            Item::Answer { .. } => "the answer".into(),
            Item::Reasoning { .. } => "the thought".into(),
            Item::Tool(tool) if tool.subagent => format!("the {} report", tool.name),
            Item::Tool(tool) => format!("the {} call", tool.label().0),
            Item::Work => "the work".into(),
            _ => "it".into(),
        }
    }

    /// The item as rows, after a blank row that separates it from the one before.
    #[cfg(test)]
    pub(crate) fn lines(&self, width: usize) -> Vec<Line<'static>> {
        self.rows(width).into_iter().map(|row| row.line).collect()
    }

    pub(super) fn rows_after(&self, previous: &[Item], width: usize) -> Vec<Row> {
        let mut rows = self.rows(width);
        if matches!(
            self,
            Self::Answer { opens: true, .. } | Self::Update { opens: true, .. }
        ) && reply_gap(previous)
        {
            rows.insert(0, Row::default());
        }
        rows
    }

    /// The item as rows, after a blank row that separates it from the one before, each knowing where its text is.
    pub(crate) fn rows(&self, width: usize) -> Vec<Row> {
        let theme = theme();
        let inner = block::inner(width);
        let mut out = vec![Row::default()];
        match self {
            Item::User(text) => {
                let columns = prompt_text_width(width);
                let padding = std::iter::repeat_n(Text::default(), PROMPT_PADDING.into());
                let body = text
                    .split('\n')
                    .flat_map(|line| prompt_rows(line.trim_end_matches('\r'), columns, usize::MAX));
                for (i, mut text) in padding.clone().chain(body).chain(padding).enumerate() {
                    let marker = if i == usize::from(PROMPT_PADDING) {
                        prompt_marker()
                    } else {
                        Span::raw(" ")
                    };
                    text.line.style = user_message_style();
                    let mut row = Row::marked(marker, theme.band, text, width);
                    row.full_width = true;
                    out.push(row);
                }
            }
            Item::Update { text, opens } | Item::Answer { text, opens } => {
                if !opens {
                    // The reply supplies its own paragraph break.
                    out.clear();
                }
                out.extend(reply_rows(text.trim_end(), *opens, width));
            }
            // Drawn as part of their run.
            Item::Work | Item::Reasoning { .. } => out.clear(),
            Item::Tool(tool) => out.extend(tool.rows(width, false)),
            Item::Notice(Level::Info, text) => out.extend(block::notice_rows(text, width)),
            Item::Facts(text) => {
                // Right under the turn's last block, dim.
                out.clear();
                out.extend(
                    plain_text(text, inner, dim())
                        .into_iter()
                        .map(|row| Row::from(row.led(Span::raw("  ")))),
                );
            }
            Item::Notice(level, text) => {
                let (word, colour) = match level {
                    Level::Error => ("error", theme.error),
                    _ => ("note", theme.warn),
                };
                let mut rows = plain(
                    text,
                    inner.saturating_sub(word.len() + 2).max(8),
                    Style::new(),
                );
                let first = if rows.is_empty() {
                    Line::default()
                } else {
                    rows.remove(0)
                };
                let indent = " ".repeat(word.len() + 2);
                let rest = rows
                    .into_iter()
                    .map(|mut row| {
                        row.spans.insert(0, Span::raw(indent.clone()));
                        row
                    })
                    .collect();
                out.extend(Block::new(word, colour, first.spans).body(rest).rows(width));
            }
        }
        out
    }
}

/// Clip to terminal cells, leaving room for an ellipsis.
pub(crate) fn clip(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut clipped: String = Span::raw(text)
        .styled_graphemes(Style::default())
        .map(|glyph| glyph.symbol)
        .take_while(|glyph| {
            used += glyph.width();
            used < width
        })
        .collect();
    clipped.push('…');
    clipped
}

/// A call in a line: its path or pattern when it has one, else its input.
/// How a tool, or a subagent, is named in the transcript.
fn title(name: &str) -> &str {
    match (ToolKind::of(name).title(), name) {
        (Some(title), _) => title,
        (None, "explore") => "Explore",
        (None, other) => other,
    }
}

/// How a call is named in a line of its own: an MCP tool as `server · tool`, the others by [`title`].
fn named(name: &str) -> String {
    match mcp_name(name) {
        Some((server, tool)) => format!("{server} · {tool}"),
        None => title(name).to_owned(),
    }
}

/// An MCP tool's server and tool, from its `<server>__<tool>` name.
fn mcp_name(name: &str) -> Option<(&str, &str)> {
    name.split_once("__")
        .filter(|(server, tool)| !server.is_empty() && !tool.is_empty())
}

/// What a call acts on, in a few words. An MCP call whose input doesn't name it shows without one, rather than with
/// its JSON.
fn display_summary(name: &str, input: &Value) -> String {
    if let Some((tool, inner)) = through_catalog(name, input) {
        return display_summary(&tool, &inner);
    }
    if mcp_name(name).is_none() {
        return tool_summary(name, input);
    }
    let text = [
        "keywords",
        "query",
        "jql",
        "issueIdOrKey",
        "name",
        "path",
        "url",
        "natural_language_query",
    ]
    .into_iter()
    .find_map(|key| {
        let value = &input[key];
        let text = if let Some(values) = value.as_array() {
            values
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            value.as_str()?.to_owned()
        };
        (!text.trim().is_empty()).then_some(text)
    })
    .unwrap_or_default();
    clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), 88)
}

/// A call through `run_tool` (the catalog's way to a deferred tool): the tool it names and that tool's input.
fn through_catalog(name: &str, input: &Value) -> Option<(String, Value)> {
    if name != "run_tool" {
        return None;
    }
    let tool = input["name"].as_str()?.to_owned();
    let inner = match &input["input"] {
        Value::String(text) => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.clone()))
        }
        other => other.clone(),
    };
    Some((tool, inner))
}

/// The name a call is shown under, and whether it is a subagent's: a task is shown as its subagent, a call through
/// `run_tool` as the tool it runs.
fn shown_name(name: &str, input: &Value) -> (String, bool) {
    if let Some((tool, _)) = through_catalog(name, input) {
        return (tool, false);
    }
    match (name, input["agent"].as_str()) {
        ("task", Some(agent)) => (agent.to_owned(), true),
        _ => (name.to_owned(), false),
    }
}

/// A call in a line, as the agents strip says what a subagent is doing: `Search fn main`, `exa · web_search q`.
pub(crate) fn call_line(name: &str, input: &Value) -> String {
    let (shown, _) = shown_name(name, input);
    format!("{} {}", named(&shown), tool_summary(name, input))
}

/// A subagent's calls, from its session's messages, as the transcript lists them under it.
pub(crate) fn subagent_calls(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::ToolCall { name, input, .. } => {
                let (shown, _) = shown_name(name, input);
                Some(format!("{} {}", named(&shown), tool_summary(name, input)))
            }
            _ => None,
        })
        .collect()
}

/// A subagent's tool call, from the line the task tool logs for it (`grep {"pattern":…}`), as the transcript
/// names it.
fn subagent_call(line: &str) -> String {
    let (name, input) = line.split_once(' ').unwrap_or((line, ""));
    match serde_json::from_str::<Value>(input) {
        Ok(input) => format!("{} {}", named(name), tool_summary(name, &input)),
        Err(_) => clip(line, 160),
    }
}

pub(crate) fn tool_summary(name: &str, input: &Value) -> String {
    let text = match name {
        "task" => input["description"]
            .as_str()
            .or(input["prompt"].as_str())
            .map(str::to_owned),
        "read" => input["path"].as_str().map(str::to_owned),
        "grep" | "glob" => input["pattern"].as_str().map(str::to_owned),
        "exec_command" => input["cmd"].as_str().map(|cmd| {
            match input["sandbox_permissions"] == "require_escalated" {
                true => format!("{cmd}  (outside the sandbox)"),
                false => cmd.to_owned(),
            }
        }),
        "write_stdin" => {
            let id = &input["session_id"];
            Some(match input["chars"].as_str().unwrap_or_default() {
                "" => format!("wait for {id}"),
                "\u{3}" => format!("interrupt {id}"),
                chars => format!("{id}: {}", chars.escape_debug()),
            })
        }
        "apply_patch" => {
            let files: Vec<&str> = input["input"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .filter_map(|l| {
                    ["*** Add File: ", "*** Update File: ", "*** Delete File: "]
                        .iter()
                        .find_map(|p| l.strip_prefix(p))
                })
                .collect();
            Some(match files.as_slice() {
                [] => String::new(),
                [path] => (*path).to_owned(),
                _ => format!("{} files", files.len()),
            })
        }
        "update_plan" => input["explanation"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| Some(String::new())),
        "run_tool" => through_catalog(name, input).map(|(tool, inner)| tool_summary(&tool, &inner)),
        // An MCP tool: what it searches for or opens, when it says.
        _ => ["query", "url", "urls", "path", "name", "text"]
            .iter()
            .find_map(|key| match &input[*key] {
                serde_json::Value::String(text) => Some(text.clone()),
                serde_json::Value::Null => None,
                other => Some(other.to_string()),
            }),
    }
    .unwrap_or_else(|| input.to_string());
    clip(&text.replace('\n', " ⏎ "), 160)
}

/// What the agent is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Activity {
    Idle,
    Thinking,
    Generating,
    Running,
}

/// A call as the transcript shows it, live or read back from a session, and the call itself, for what it does to
/// the plan and the files changed once it succeeds.
struct CallCard {
    /// The tool, or for a task the subagent.
    name: String,
    subagent: bool,
    summary: String,
    scope: String,
    details: Details,
    /// The files it changed, for a command.
    edits: patch::Edits,
    tool: String,
    input: Value,
}

impl CallCard {
    fn new(name: &str, input: &Value) -> Self {
        let (shown, subagent) = shown_name(name, input);
        Self {
            name: shown,
            subagent,
            summary: display_summary(name, input),
            scope: tool_scope(name, input),
            details: tool_details(name, input),
            edits: patch::Edits::default(),
            tool: name.to_owned(),
            input: input.clone(),
        }
    }

    /// A result whose call is not in the session.
    fn unknown() -> Self {
        Self {
            name: "tool".into(),
            subagent: false,
            summary: String::new(),
            scope: String::new(),
            details: Details::None,
            edits: patch::Edits::default(),
            tool: String::new(),
            input: Value::Null,
        }
    }

    /// Takes the files the call changed, as its tool recorded them.
    fn edited(&mut self, edits: patch::Edits, failed: bool) {
        match &mut self.details {
            // A patch that failed shows what it attempted.
            Details::Patch(files) if !failed => *files = edits.files,
            Details::Patch(_) => {}
            _ => self.edits.extend(edits),
        }
    }

    /// The call finished, with its subagent's calls and time for a task.
    fn finish(
        self,
        output: &str,
        is_error: bool,
        children: Vec<String>,
        seconds: Option<u64>,
    ) -> ToolOutput {
        ToolOutput {
            name: self.name,
            summary: self.summary,
            scope: self.scope,
            output: output.to_owned(),
            is_error,
            // Under a second is not shown, live or replayed; a subagent's time always is.
            seconds: seconds.filter(|s| self.subagent || *s >= 1),
            children,
            subagent: self.subagent,
            details: self.details,
            edits: self.edits,
            ..Default::default()
        }
    }
}

/// A call under way.
struct Running {
    call_id: String,
    card: CallCard,
    /// For a subagent, its tool calls so far.
    children: Vec<String>,
    started: Instant,
}

impl Running {
    fn new(call_id: &str, name: &str, input: &Value) -> Self {
        Self {
            call_id: call_id.to_owned(),
            card: CallCard::new(name, input),
            children: Vec::new(),
            started: Instant::now(),
        }
    }
}

/// The display state of one session.
///
/// A reply goes to the scrollback as it streams, not when it ends: the answer paragraph by paragraph (at blank
/// lines outside code blocks, so its markdown renders as a whole). Reasoning goes there whole once the answer (or a
/// tool call) starts, to be read among the calls it came between. Only the part still being written is live, so text
/// never moves once it is on the screen.
pub(crate) struct View {
    committed: Vec<Item>,
    /// The model calls of the turn under way, for the line under it.
    turn_calls: Vec<super::facts::Call>,
    /// The lines of a stored conversation's turns, in order, for its replay.
    turn_facts: Vec<Option<String>>,
    /// Read again after its turn ended: that turn's late events are ignored until the next starts.
    ended: bool,
    /// The reply's text so far, and how much of it is already in the scrollback.
    streaming: String,
    streamed: usize,
    /// Its reasoning, and when the reasoning started.
    reasoning: String,
    thinking_since: Option<Instant>,
    running: Vec<Running>,
    commands: BTreeMap<u32, Arc<ToolOutput>>,
    /// The diffs patches and commands recorded, by call id, for replaying them.
    edits: HashMap<String, patch::Edits>,
    /// Whether the message streaming now is an update rather than the answer, whether its first paragraph is
    /// in the scrollback, and whether this model call streamed any text.
    update: bool,
    opened: bool,
    streamed_text: bool,
    /// Joined partway through a message ([`Self::follow`]): its deltas so far were missed, so the rest are
    /// dropped and the message shows whole once it is stored.
    joined: bool,
    /// What the conversation read on joining already holds, while events it holds may still arrive.
    replay: Option<Replay>,
    /// The latest plan's steps and their status, and the files changed in the session, with lines added and
    /// removed.
    plan: Vec<plan::Step>,
    changes: BTreeMap<String, (usize, usize)>,
    /// Set when the scrollback is to be wiped before the next items are written.
    cleared: bool,
    pub(crate) activity: Activity,
    /// When the turn started.
    pub(crate) since: Option<Instant>,
    /// Whether this turn showed a plan, which the transcript keeps as one block, brought up to date.
    planned: bool,
}

/// The conversation as read on joining a turn under way: its assistant messages since the last prompt, and its
/// calls, started and answered.
struct Replay {
    messages: Vec<Message>,
    next: usize,
    called: std::collections::HashSet<String>,
    answered: std::collections::HashSet<String>,
}

impl Replay {
    fn new(messages: &[Message]) -> Self {
        let start = messages
            .iter()
            .rposition(|m| m.role == Role::User)
            .map_or(0, |i| i + 1);
        let mut called = std::collections::HashSet::new();
        let mut answered = std::collections::HashSet::new();
        for content in messages.iter().flat_map(|m| &m.content) {
            match content {
                Content::ToolCall { id, .. } => {
                    called.insert(id.clone());
                }
                Content::ToolResult { call_id, .. } => {
                    answered.insert(call_id.clone());
                }
                _ => {}
            }
        }
        Self {
            messages: messages[start..]
                .iter()
                .filter(|m| m.role == Role::Assistant)
                .cloned()
                .collect(),
            next: 0,
            called,
            answered,
        }
    }
}

impl View {
    pub(crate) fn new() -> Self {
        Self {
            edits: HashMap::new(),
            committed: Vec::new(),
            turn_calls: Vec::new(),
            turn_facts: Vec::new(),
            ended: false,
            streaming: String::new(),
            streamed: 0,
            reasoning: String::new(),
            thinking_since: None,
            running: Vec::new(),
            commands: BTreeMap::new(),
            update: false,
            opened: false,
            streamed_text: false,
            joined: false,
            replay: None,
            plan: Vec::new(),
            changes: BTreeMap::new(),
            cleared: false,
            activity: Activity::Idle,
            since: None,
            planned: false,
        }
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.activity != Activity::Idle
    }

    /// Adds an item, in place of the one its command had.
    pub(crate) fn push(&mut self, item: Item) {
        // During replay several polls can arrive before the transcript drains the queue.
        if let Some(id) = item.command_id()
            && let Some(command) = self
                .committed
                .iter_mut()
                .rfind(|c| c.command_id() == Some(id))
        {
            *command = item;
            return;
        }
        self.committed.push(item);
    }

    /// A turn done: the step its plan left in progress is done too, and the plan's block says so.
    fn finish_plan(&mut self) {
        let mut changed = false;
        for step in &mut self.plan {
            if step.status == plan::Status::InProgress {
                step.status = plan::Status::Completed;
                changed = true;
            }
        }
        if !changed || !self.planned {
            return;
        }
        self.push(Item::Tool(Arc::new(ToolOutput {
            name: "update_plan".into(),
            output: "Plan updated".into(),
            details: Details::Plan(self.plan.clone()),
            ..ToolOutput::default()
        })));
    }

    /// The latest plan's steps and their status.
    #[cfg(test)]
    pub(crate) fn plan(&self) -> &[plan::Step] {
        &self.plan
    }

    /// The files changed in the session, with lines added and removed.
    #[cfg(test)]
    pub(crate) fn changes(&self) -> &BTreeMap<String, (usize, usize)> {
        &self.changes
    }

    /// Takes what a call did into the plan and the changed files.
    fn track(&mut self, name: &str, input: &Value) {
        match name {
            "update_plan" => self.plan = plan::steps(input),
            "apply_patch" => {
                self.count_changes(patch::counts(input["input"].as_str().unwrap_or_default()))
            }
            _ => {}
        }
    }

    fn count_changes(&mut self, changes: Vec<(String, usize, usize)>) {
        for (file, added, removed) in changes {
            let entry = self.changes.entry(file).or_default();
            entry.0 += added;
            entry.1 += removed;
        }
    }

    pub(crate) fn notice(&mut self, level: Level, text: impl Into<String>) {
        self.push(Item::Notice(level, text.into()));
    }

    /// Wipes the transcript: the scrollback is cleared before the next items are written.
    pub(crate) fn clear(&mut self) {
        self.committed.clear();
        self.commands.clear();
        self.plan.clear();
        self.changes.clear();
        self.cleared = true;
    }

    /// Shows a turn under way, for a conversation joined while it runs (`messages`, as replayed): the calls
    /// without results yet run on, and its events take it from here.
    pub(crate) fn follow(&mut self, messages: &[Message]) {
        // The turn under way has no line yet: it gets one when it ends.
        if matches!(self.committed.last(), Some(Item::Facts(_))) {
            self.committed.pop();
        }
        let answered: std::collections::HashSet<&str> = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                Content::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        for content in messages.iter().flat_map(|m| &m.content) {
            if let Content::ToolCall { id, name, input } = content
                && !answered.contains(id.as_str())
            {
                self.running.push(Running::new(id, name, input));
            }
        }
        self.activity = if self.running.is_empty() {
            Activity::Thinking
        } else {
            Activity::Running
        };
        self.since = Some(Instant::now());
        self.joined = true;
        self.replay = Some(Replay::new(messages));
    }

    /// The conversation was read again after its turn ended: that turn's events still on their way are in it, and
    /// show nothing more.
    pub(crate) fn already_shown(&mut self) {
        self.ended = true;
    }

    /// Whether `event` is one the conversation read on joining already showed. Events come in the order their
    /// records were stored, so the first one it doesn't hold ends the replay: all after it are new.
    fn replayed(&mut self, event: &Event) -> bool {
        let Some(replay) = &mut self.replay else {
            return false;
        };
        let held = match event {
            Event::MessageAppended { message, .. } if message.role == Role::Assistant => {
                match replay.messages[replay.next..]
                    .iter()
                    .position(|m| m == message)
                {
                    Some(i) => {
                        replay.next += i + 1;
                        true
                    }
                    None => false,
                }
            }
            Event::ActionStarted { call_id, .. } => replay.called.contains(call_id),
            Event::ActionResult { call_id, .. } => replay.answered.contains(call_id),
            // About a call it holds the result of: it is already shown.
            Event::ActionLog { call_id, .. } => return replay.answered.contains(call_id),
            // A message starting may be one it holds: its text shows once it is stored, as when joined.
            Event::MessageStarted { phase, .. } => {
                self.update = *phase == Some(Phase::Commentary);
                return true;
            }
            Event::ReasoningDelta { .. } => return true,
            Event::TurnCompleted { .. } => false,
            _ => return false,
        };
        if !held {
            self.replay = None;
        }
        held
    }

    /// Whether the scrollback is to be wiped, once.
    pub(crate) fn take_cleared(&mut self) -> bool {
        std::mem::take(&mut self.cleared)
    }

    /// The items finished since the last call, oldest first, for the scrollback.
    pub(crate) fn take_committed(&mut self) -> Vec<Item> {
        std::mem::take(&mut self.committed)
    }

    fn finish_tool(&mut self, call_id: &str, mut tool: ToolOutput) {
        if tool.name == "exec_command" {
            tool.command_id = Some(call_id.to_owned());
        }
        self.planned |= tool.name == "update_plan" && !tool.is_error;
        let changes = tool.edits.files.iter().map(|file| file.counts()).collect();
        self.count_changes(changes);
        if let Details::Stdin { session, wait } = tool.details {
            // What changed while it was waited on is the command's doing.
            if let Some(command) = self.commands.get_mut(&session)
                && !tool.edits.files.is_empty()
            {
                let edits = std::mem::take(&mut tool.edits);
                Arc::make_mut(command).edits.extend(edits);
                let item = Item::Tool(command.clone());
                self.push(item);
            }
            if !tool.is_error && self.update_command(session, &tool.output) && wait {
                return;
            }
        }
        if !tool.is_error
            && tool.name == "exec_command"
            && let Some(session) = exec_session(&tool.output)
        {
            let command = Arc::new(tool);
            self.commands.insert(session, command.clone());
            self.push(Item::Tool(command));
            return;
        }
        tool.command_started = None;
        self.push(Item::Tool(Arc::new(tool)));
    }

    /// Fold a poll into its command. Preserve earlier chunks for Enter and for the final diagnostic.
    fn update_command(&mut self, session: u32, report: &str) -> bool {
        let Some((header, chunk)) = report.split_once("Output:\n") else {
            return false;
        };
        let Some(command) = self.commands.get_mut(&session) else {
            return false;
        };
        if chunk.is_empty() && exec_session(header) == Some(session) {
            return true;
        }
        let cmd = Arc::make_mut(command);
        let (previous, body) = cmd.output.split_once("Output:\n").unwrap_or(("", ""));
        // An exit notification can arrive before the last read of the process output.
        let header = if exec_exit(previous).is_some() && exec_session(header).is_some() {
            previous
        } else {
            header
        };
        cmd.output = format!("{header}Output:\n{body}{chunk}");
        if exec_exit(report).is_some() {
            cmd.ended();
        }
        let item = Item::Tool(command.clone());
        if exec_exit(report).is_some() {
            self.commands.remove(&session);
        }
        self.push(item);
        true
    }

    pub(super) fn command_exit(&mut self, session: u32, code: i32, tail: Vec<String>) -> bool {
        let Some(command) = self.commands.get_mut(&session) else {
            return false;
        };
        let cmd = Arc::make_mut(command);
        cmd.exit_tail = tail;
        cmd.ended();
        let body = cmd
            .output
            .split_once("Output:\n")
            .map_or("", |(_, body)| body);
        cmd.output = format!("Process exited with code {code}\nOutput:\n{body}");
        let item = Item::Tool(command.clone());
        self.push(item);
        true
    }

    /// The calls running now: a subagent with its latest calls under it. One that is over in a moment never shows.
    pub(crate) fn running_lines(&self, width: usize, tick: usize) -> Vec<Row> {
        const MOMENT: std::time::Duration = std::time::Duration::from_secs(1);
        let mut out: Vec<Row> = Vec::new();
        for call in &self.running {
            // A command waited on has a row of its own already.
            let waits = match &call.card.details {
                Details::Stdin { session, wait } => *wait && self.commands.contains_key(session),
                _ => false,
            };
            let elapsed = call.started.elapsed();
            if waits || elapsed < MOMENT {
                continue;
            }
            if !out.is_empty() {
                out.push(Row::default());
            }
            let card = &call.card;
            let mut facts = duration(elapsed.as_secs());
            let mut under = Vec::new();
            let what = if card.subagent {
                if !call.children.is_empty() {
                    let calls = counted(call.children.len(), "call", "calls");
                    facts = format!("{calls} · {facts}");
                }
                under.push(card.summary.clone());
                let shown = call.children.len().saturating_sub(LIVE_CHILDREN);
                under.extend_from_slice(&call.children[shown..]);
                card.name.clone()
            } else if let Some((server, tool)) = mcp_name(&card.name) {
                under.push(format!("{tool} {}", card.summary));
                server.to_owned()
            } else {
                let kind = ToolKind::of(&card.name);
                under.push(match kind {
                    ToolKind::Exec => format!("$ {}", card.summary),
                    _ => card.summary.clone(),
                });
                kind.running().unwrap_or(&card.name).to_owned()
            };
            under.retain(|line| !line.trim().is_empty());
            out.extend(running_rows(&what, &facts, &under, width, tick));
        }
        out
    }

    /// The tokens the model wrote this turn, in the calls it finished.
    pub(super) fn written(&self) -> u64 {
        self.turn_calls.iter().map(|call| call.output).sum()
    }

    /// Ends the reasoning: it goes to the scrollback whole.
    fn collapse_reasoning(&mut self) {
        let reasoning = std::mem::take(&mut self.reasoning);
        let seconds = self
            .thinking_since
            .take()
            .map(|since| since.elapsed().as_secs());
        if !reasoning.trim().is_empty() {
            self.push(Item::Reasoning {
                text: reasoning.trim().to_owned(),
                seconds,
            });
        }
    }

    /// Moves the reply's finished paragraphs to the scrollback; with `all`, the rest too.
    fn commit_text(&mut self, all: bool) {
        let rest = &self.streaming[self.streamed..];
        let end = match all {
            true => rest.len(),
            false => paragraph_end(rest),
        };
        if end == 0 {
            return;
        }
        // Keep the source separators for copying the whole reply; rendering trims each chunk.
        let text = &rest[..end];
        if !text.trim().is_empty() {
            // Paragraphs keep the blank line between them, as the whole reply rendered would have.
            let opens = !self.opened;
            self.opened = true;
            self.push(Item::reply(text, self.update, opens));
        }
        self.streamed += end;
    }

    /// Ends the reply being streamed, whatever is left of it going to the scrollback.
    fn finish_reply(&mut self) {
        self.collapse_reasoning();
        self.commit_text(true);
        self.streaming.clear();
        self.streamed = 0;
        self.opened = false;
    }

    /// Shows a complete text block as a separate update or answer.
    fn push_reply(&mut self, text: &str, phase: Option<Phase>) {
        if !text.trim().is_empty() {
            self.push(Item::reply(text, phase == Some(Phase::Commentary), true));
        }
    }

    /// Keeps the diffs patches and commands recorded in a session's entries, for the next [`replay_with`](Self::replay_with).
    pub(crate) fn recall_edits(&mut self, entries: &[manifatura::Entry]) {
        self.edits = entries
            .iter()
            .filter_map(|entry| match &entry.record {
                manifatura::Record::Custom { kind, data } if kind == crate::tools::patch::KIND => {
                    patch::recorded(data)
                }
                _ => None,
            })
            .collect();
    }

    /// A stored conversation as items, without its subagents' calls.
    #[cfg(test)]
    pub(crate) fn replay(&mut self, messages: &[Message]) {
        self.replay_with(messages, &mut std::collections::HashMap::new());
    }

    /// A stored conversation as items, when a session is shown again, with each subagent's own calls, by the id
    /// of the task call that started it, to show under it.
    pub(crate) fn replay_with(
        &mut self,
        messages: &[Message],
        subagent_calls: &mut std::collections::HashMap<String, Vec<String>>,
    ) {
        self.commands.clear();
        let mut calls = std::collections::HashMap::new();
        // Each turn's line goes after it: before the next user message, and after the last turn.
        let mut facts = std::mem::take(&mut self.turn_facts).into_iter();
        let mut turns = 0usize;
        for message in messages {
            if message.role == Role::User {
                if turns > 0
                    && let Some(Some(line)) = facts.next()
                {
                    self.push(Item::Facts(line));
                }
                turns += 1;
            }
            for content in &message.content {
                match (message.role, content) {
                    (Role::System, Content::Text { text, .. }) => {
                        // Exec records this note when a command exits before its final poll.
                        if let Some(note) = text.strip_prefix("Background command ")
                            && let Some((id, rest)) = note.split_once(" (`")
                            && let Some((_, result)) = rest.rsplit_once("`) exited with code ")
                            && let Some((code, _)) = result.split_once(". Call write_stdin ")
                            && let (Ok(id), Ok(code)) = (id.parse(), code.parse())
                        {
                            self.command_exit(id, code, Vec::new());
                        }
                    }
                    (Role::User, Content::Text { text, .. }) if text != super::WAKE => {
                        self.push(Item::User(typed(text)))
                    }
                    (Role::Assistant, Content::Thinking { text, .. })
                        if !text.trim().is_empty() =>
                    {
                        self.push(Item::Reasoning {
                            text: text.trim().to_owned(),
                            seconds: None,
                        })
                    }
                    (Role::Assistant, Content::Text { text, phase }) => {
                        self.push_reply(text, *phase);
                    }
                    (Role::Assistant, Content::ToolCall { id, name, input }) => {
                        // What it did to the plan and the files counts once its result says it worked.
                        calls.insert(id.clone(), CallCard::new(name, input));
                    }
                    (
                        Role::Tool,
                        Content::ToolResult {
                            call_id,
                            output,
                            is_error,
                        },
                    ) => {
                        let mut card = calls.remove(call_id).unwrap_or_else(CallCard::unknown);
                        if !*is_error {
                            self.track(&card.tool, &card.input);
                        }
                        // A subagent's own calls are in its session, not this one: they show when given.
                        let children = match card.subagent {
                            true => subagent_calls.remove(call_id).unwrap_or_default(),
                            false => Vec::new(),
                        };
                        if let Some(edits) = self.edits.remove(call_id) {
                            card.edited(edits, *is_error);
                        }
                        self.finish_tool(call_id, card.finish(output, *is_error, children, None));
                    }
                    _ => {}
                }
            }
        }
        if turns > 0
            && let Some(Some(line)) = facts.next()
        {
            self.push(Item::Facts(line));
        }
    }

    /// The lines of the turns of the conversation replayed next, in order ([`super::facts::turns`]).
    pub(crate) fn set_turn_facts(&mut self, facts: Vec<Option<String>>) {
        self.turn_facts = facts;
    }

    pub(crate) fn apply(&mut self, event: &Event) {
        if self.ended {
            match event {
                Event::TurnStarted { .. } => self.ended = false,
                _ => return,
            }
        }
        if self.replayed(event) {
            return;
        }
        match event {
            Event::TurnStarted { .. } => {
                self.activity = Activity::Thinking;
                self.since = Some(Instant::now());
                self.turn_calls.clear();
                self.planned = false;
            }
            Event::StepStarted { .. } => {
                self.activity = Activity::Thinking;
                self.streamed_text = false;
                self.update = false;
            }
            Event::MessageStarted { phase, .. } => {
                // The message before it ends here; this one is an update or the answer.
                self.finish_reply();
                self.joined = false;
                self.update = *phase == Some(Phase::Commentary);
            }
            Event::ReasoningDelta { text, .. } => {
                self.thinking_since.get_or_insert_with(Instant::now);
                self.reasoning.push_str(text);
                self.activity = Activity::Thinking;
            }
            Event::TextDelta { .. } if self.joined => self.activity = Activity::Generating,
            Event::TextDelta { text, .. } => {
                // The reasoning is over once the answer starts.
                self.collapse_reasoning();
                self.streamed_text = true;
                self.streaming.push_str(text);
                self.commit_text(false);
                self.activity = Activity::Generating;
            }
            Event::MessageAppended { message, call, .. } if message.role == Role::Assistant => {
                if let Some(call) = call {
                    let cost = crate::pricing::global().cost(call);
                    self.turn_calls.push(super::facts::Call::new(call, cost));
                }
                self.finish_reply();
                // If nothing streamed, render the stored text with its original boundaries.
                if !self.streamed_text || std::mem::take(&mut self.joined) {
                    for content in &message.content {
                        if let Content::Text { text, phase } = content {
                            self.push_reply(text, *phase);
                        }
                    }
                }
            }
            Event::ActionStarted {
                call_id,
                name,
                input,
                ..
            } => {
                // What it does to the plan and the files counts once it succeeds, as when read back.
                self.running.push(Running::new(call_id, name, input));
                self.activity = Activity::Running;
            }
            Event::ActionLog { call_id, text, .. } => {
                if let Some(running) = self.running.iter_mut().find(|r| &r.call_id == call_id) {
                    running.children.push(subagent_call(text));
                }
            }
            Event::Custom { kind, data, .. } if kind == crate::tools::patch::KIND => {
                if let Some((call_id, edits)) = patch::recorded(data)
                    && let Some(running) = self.running.iter_mut().find(|r| r.call_id == call_id)
                {
                    running.card.edited(edits, false);
                }
            }
            Event::ActionResult {
                call_id,
                name,
                sent,
                duration_ms,
                ..
            } => {
                // What the model got: the tool's result, or what rho's hooks say in place of one.
                let (output, is_error) = (&sent.output, &sent.is_error);
                let tool = match self.running.iter().position(|r| &r.call_id == call_id) {
                    Some(i) => {
                        let running = self.running.remove(i);
                        if !*is_error {
                            self.track(&running.card.tool, &running.card.input);
                        }
                        // How long it ran, after any approval.
                        let seconds = duration_ms / 1000;
                        let exec = running.card.name == "exec_command";
                        let mut tool =
                            running
                                .card
                                .finish(output, *is_error, running.children, Some(seconds));
                        if exec {
                            tool.command_started = Some(running.started);
                        }
                        tool
                    }
                    None => ToolOutput {
                        name: name.clone(),
                        output: output.clone(),
                        is_error: *is_error,
                        ..Default::default()
                    },
                };
                self.finish_tool(call_id, tool);
                self.activity = match self.running.is_empty() {
                    true => Activity::Thinking,
                    false => Activity::Running,
                };
            }
            Event::Compacted {
                tokens_before,
                tokens_after,
                ..
            } => {
                self.notice(
                    Level::Info,
                    format!(
                        "context compacted: {} → {} tokens",
                        tokens(*tokens_before),
                        tokens(*tokens_after)
                    ),
                );
            }
            Event::TurnCompleted { result, .. } => {
                // What an interrupted reply got to stays on the screen.
                self.finish_reply();
                if result.is_ok() {
                    self.finish_plan();
                }
                for call in std::mem::take(&mut self.running) {
                    if call.card.name == "exec_command" {
                        self.finish_tool(
                            &call.call_id,
                            ToolOutput {
                                name: call.card.name,
                                summary: call.card.summary,
                                output: "Command ended without a result".into(),
                                is_error: true,
                                ..Default::default()
                            },
                        );
                    }
                }
                self.activity = Activity::Idle;
                let seconds = self.since.take().map(|since| since.elapsed().as_secs());
                let calls = std::mem::take(&mut self.turn_calls);
                if let Some(line) = super::facts::line(&calls, seconds) {
                    self.push(Item::Facts(line));
                }
                match result {
                    Ok(manifatura::TurnStatus::Suspended { kind, .. }) => {
                        self.notice(Level::Warn, format!("paused: {kind}"));
                    }
                    Ok(_) => {}
                    Err(Error::Aborted) => self.notice(Level::Warn, "interrupted"),
                    Err(error) => self.notice(Level::Error, format!("error: {error}")),
                }
            }
            _ => {}
        }
    }

    pub(super) fn starts_reply(&self) -> bool {
        !self.opened && !self.streaming[self.streamed..].trim().is_empty()
    }

    /// A continuing reply already includes its paragraph separator in the live rows.
    pub(super) fn continues_reply(&self) -> bool {
        self.opened && !self.streaming[self.streamed..].trim().is_empty()
    }

    /// The live part: what is being written and not yet in the scrollback, limited to its last `max` lines.
    pub(crate) fn live_rows(&self, width: usize, max: usize) -> Vec<Row> {
        let mut out = Vec::new();
        let text = &self.streaming[self.streamed..];
        if !text.trim().is_empty() {
            out.extend(reply_rows(text, !self.opened, width));
        }
        if out.len() > max {
            out.drain(..out.len() - max);
        }
        out
    }
}

/// Only commit at a complete paragraph or closing fence. Every previous commit ended outside a block.
fn paragraph_end(rest: &str) -> usize {
    let mut fence: Option<(u8, usize)> = None;
    let mut end = 0;
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if !line.ends_with('\n') {
            break;
        }
        at += line.len();
        let trimmed = line.trim_start_matches(' ');
        let marker = trimmed.as_bytes().first().copied();
        if line.len() - trimmed.len() <= 3
            && let Some(marker @ (b'`' | b'~')) = marker
        {
            let length = trimmed.bytes().take_while(|&b| b == marker).count();
            let tail = &trimmed[length..];
            match fence {
                Some((open, min)) if marker == open && length >= min && tail.trim().is_empty() => {
                    fence = None;
                    end = at;
                }
                None if length >= 3 && (marker == b'~' || !tail.contains('`')) => {
                    fence = Some((marker, length))
                }
                _ => {}
            }
        } else if fence.is_none() && line.trim().is_empty() {
            end = at;
        }
    }
    end
}

/// `12.3k`, `850`.
pub(crate) fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000_000.. => format!("{:.2}M", n as f64 / 1_000_000.0),
        _ => format!("{:.1}k", n as f64 / 1_000.0),
    }
}

/// What `/name task` sends the agent once the subagent has reported: the report, then the task.
pub(crate) fn agent_message(agent: &str, task: &str, report: &str) -> String {
    format!(
        "<agent_report name=\"{agent}\">\n{}\n</agent_report>\n\n{}\n\n{task}",
        report.trim(),
        agent_note(agent)
    )
}

/// What the agent is told of a report a subagent wrote for the user.
fn agent_note(agent: &str) -> String {
    format!(
        "The {agent} subagent worked on my request; its report is above. Answer from it, and check something \
         yourself only where it left it unclear."
    )
}

/// The note of an earlier version, which only `/explore` used, so that its sessions still show as typed.
const EXPLORE_NOTE: &str = "The explore subagent looked into my question; its report is above. Answer from it, and read a \
                            file yourself only to check something it left unclear.";

/// What the person typed for a user message: a skill started with `/skill:name request` was sent as the skill's
/// instructions and then the request, and shows as the command again; a task handed to a subagent with
/// `/name task`, sent with its report, shows as the command.
pub(crate) fn typed(text: &str) -> String {
    if let Some(rest) = text.strip_prefix("<agent_report name=\"")
        && let Some((agent, rest)) = rest.split_once("\">\n")
        && let Some((_, after)) = rest.rsplit_once("\n</agent_report>\n\n")
        && let Some(task) = after.strip_prefix(&agent_note(agent))
    {
        return format!("/{agent} {}", task.trim_start());
    }
    if let Some(rest) = text.strip_prefix("<explore_report>\n")
        && let Some((_, after)) = rest.rsplit_once("\n</explore_report>\n\n")
        && let Some(question) = after.strip_prefix(EXPLORE_NOTE)
    {
        return format!("/explore {}", question.trim_start());
    }
    if text == super::WAKE {
        return "(a background command exited)".to_owned();
    }
    let Some(rest) = text.strip_prefix("<skill_content name=\"") else {
        return text.to_owned();
    };
    let (Some((name, _)), Some((_, request))) = (
        rest.split_once('"'),
        rest.split_once("</skill_content>\n\n"),
    ) else {
        return text.to_owned();
    };
    match request == format!("Use the {name} skill.") {
        true => format!("/skill:{name}"),
        false => format!("/skill:{name} {request}"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_skill_message_replays_as_its_command() {
        let sent = "<skill_content name=\"codebase-tour\">\nBody.\n</skill_content>\n\n";
        assert_eq!(
            super::typed(&format!("{sent}how does chat work?")),
            "/skill:codebase-tour how does chat work?"
        );
        assert_eq!(
            super::typed(&format!("{sent}Use the codebase-tour skill.")),
            "/skill:codebase-tour"
        );
        assert_eq!(super::typed("hello"), "hello");
        assert_eq!(
            super::typed(super::super::WAKE),
            "(a background command exited)"
        );
        let sent = super::agent_message("explore", "where is main?", "main is in src/main.rs:1\n");
        assert_eq!(super::typed(&sent), "/explore where is main?");
        let sent = super::agent_message("reviewer", "the last commit", "Looks fine.");
        assert_eq!(super::typed(&sent), "/reviewer the last commit");
    }

    use super::*;
    use manifatura::Usage;
    use serde_json::json;

    /// Rows as text, each run of spaces made one, so a test reads the order, not the padding.
    fn squash(lines: &[impl ToString]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.to_string()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    #[test]
    fn a_task_shows_its_subagent_and_what_it_does() {
        let mut view = View::new();
        let turn = "t".to_owned();
        view.apply(&Event::TurnStarted { turn: turn.clone() });
        view.apply(&Event::ActionStarted {
            turn: turn.clone(),
            call_id: "1".into(),
            name: "task".into(),
            input: json!({ "agent": "explore", "description": "where main is", "prompt": "Find main." }),
        });
        assert!(view.running_lines(60, 0).is_empty(), "only just started");
        view.running[0].started -= std::time::Duration::from_secs(5);
        assert_eq!(
            squash(&view.running_lines(60, 0)),
            ["• explore · 5s", "└ where main is"]
        );
        for text in [
            r#"glob {"pattern":"**/*.rs"}"#,
            r#"grep {"pattern":"fn main"}"#,
        ] {
            view.apply(&Event::ActionLog {
                turn: turn.clone(),
                call_id: "1".into(),
                text: text.into(),
            });
        }
        assert_eq!(
            squash(&view.running_lines(60, 0)),
            [
                "• explore · 2 calls · 5s",
                "└ where main is",
                "Find **/*.rs",
                "Search fn main"
            ]
        );
        view.apply(&Event::ActionResult {
            turn,
            call_id: "1".into(),
            name: "task".into(),
            outcome: Ok(crate::ui::tool_result("main is in src/main.rs:1", false)),
            sent: crate::ui::tool_result("main is in src/main.rs:1", false),
            duration_ms: 0,
        });
        let items = view.take_committed();
        let lines = squash(&items[0].lines(60));
        assert!(
            lines[1].starts_with("explore where main is 2 calls · ") && lines[1].ends_with('s'),
            "{lines:?}"
        );
        assert_eq!(lines[2..], ["main is in src/main.rs:1"]);
    }

    /// The lines a finished call shows, after starting and ending it.
    fn finished(name: &str, input: serde_json::Value, output: &str) -> Vec<String> {
        let mut view = View::new();
        let turn = "t".to_owned();
        view.apply(&Event::TurnStarted { turn: turn.clone() });
        view.apply(&Event::ActionStarted {
            turn: turn.clone(),
            call_id: "1".into(),
            name: name.into(),
            input,
        });
        view.apply(&Event::ActionResult {
            turn,
            call_id: "1".into(),
            name: name.into(),
            outcome: Ok(crate::ui::tool_result(output, false)),
            sent: crate::ui::tool_result(output, false),
            duration_ms: 0,
        });
        shown(view.take_committed().remove(0), false)
    }

    /// What the transcript shows of a call on its own, or opened.
    fn shown(item: Item, open: bool) -> Vec<String> {
        squash(&match (item.joins(), open) {
            (true, _) => work::head(&[Item::Work, item], 80, open),
            (false, false) => item.rows(80),
            (false, true) => item.open_rows(80),
        })
    }

    #[test]
    fn commands_show_their_exit_code_or_session() {
        let report =
            "Chunk ID: a\nWall time: 0.1 seconds\nProcess exited with code 2\nOutput:\nerror: no\n";
        let lines = finished("exec_command", json!({"cmd": "cargo test"}), report);
        assert_eq!(lines, ["", "✗ Ran cargo test exit 2", "error: no"]);
        let report = "Chunk ID: a\nWall time: 10 seconds\nProcess running with session ID 3\nOutput:\nready\n";
        let input = json!({"cmd": "npm run dev", "sandbox_permissions": "require_escalated"});
        let lines = finished("exec_command", input, report);
        assert_eq!(
            lines[1..],
            [
                "• Running · task 3 · 0s",
                "└ $ npm run dev (outside the sandbox)",
                "ready"
            ]
        );
        let lines = finished(
            "write_stdin",
            json!({"session_id": 3, "chars": "\u{3}"}),
            "Process exited with code 130\nOutput:\n",
        );
        assert_eq!(lines[1], "✗ Sent interrupt 3 exit 130");
    }

    #[test]
    fn an_mcp_tool_shows_its_server_and_opens_to_its_fields() {
        let input = json!({"query": "ratatui"});
        assert_eq!(
            finished("exa__web_search", input.clone(), "first\nsecond"),
            ["", "exa web_search ratatui"]
        );
        // Through the catalog it shows as the tool it runs.
        let input = json!({"name": "exa__web_search", "input": input});
        assert_eq!(
            finished("run_tool", input, "one result"),
            ["", "exa web_search ratatui"]
        );
        let result = json!({
            "content": "# rho\n\nA coding agent.",
            "range": {"from": 64, "to": 86},
            "tags": ["a", "b"],
            "a_rather_long_field_name": [{"deep": 1}],
            "more": null
        });
        let call = CallCard::new("memento__read", &json!({"path": "rho.md"}));
        let item = Item::Tool(Arc::new(call.finish(
            &result.to_string(),
            false,
            vec![],
            None,
        )));
        assert_eq!(
            shown(item, true),
            [
                "",
                "▾ memento read rho.md",
                "a_rather_long_field_name",
                "[",
                "{",
                "\"deep\": 1",
                "}",
                "]",
                "content # rho",
                "",
                "A coding agent.",
                "more null",
                "range from 64, to 86",
                "tags a, b",
            ]
        );
    }

    #[test]
    fn a_subagents_calls_come_from_its_session() {
        let child = [
            Message::user("find it"),
            Message::new(
                Role::Assistant,
                vec![
                    Content::ToolCall {
                        id: "x".into(),
                        name: "grep".into(),
                        input: json!({"pattern": "fn main"}),
                    },
                    Content::ToolCall {
                        id: "y".into(),
                        name: "linear__list_issues".into(),
                        input: json!({"query": "bug"}),
                    },
                ],
            ),
        ];
        assert_eq!(
            subagent_calls(&child),
            ["Search fn main", "linear · list_issues bug"]
        );

        // Opened, it lists them all, then its report.
        let parent = [
            Message::user("look"),
            Message::new(
                Role::Assistant,
                vec![Content::ToolCall {
                    id: "t1".into(),
                    name: "task".into(),
                    input: json!({"agent": "explore", "description": "find main", "prompt": "find main"}),
                }],
            ),
            Message::new(
                Role::Tool,
                vec![Content::ToolResult {
                    call_id: "t1".into(),
                    output: "It is in src/main.rs.".into(),
                    is_error: false,
                }],
            ),
        ];
        let mut calls = [("t1".to_owned(), subagent_calls(&child))].into();
        let mut view = View::new();
        view.replay_with(&parent, &mut calls);
        let full: Vec<String> = view
            .take_committed()
            .iter()
            .flat_map(|item| squash(&item.open_lines(80)))
            .collect();
        let at = |text: &str| {
            full.iter()
                .position(|l| l == text)
                .unwrap_or_else(|| panic!("{text}: {full:?}"))
        };
        assert!(at("· Search fn main") < at("· linear · list_issues bug"));
        assert!(at("· linear · list_issues bug") < at("It is in src/main.rs."));
    }

    #[test]
    fn a_patch_shows_each_file_and_its_diff() {
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@ fn a\n-    old();\n+    new();\n*** Add File: b.md\n+# B\n*** End Patch";
        let lines = finished(
            "apply_patch",
            json!({"input": patch}),
            "Success. Updated the following files:\nM src/a.rs\nA b.md",
        );
        assert_eq!(
            lines,
            [
                "",
                "Edited src/a.rs +1 −1",
                "- old();",
                "+ new();",
                "",
                "Edited b.md +1 −0",
                "+ # B"
            ]
        );
    }

    #[test]
    fn a_command_that_changed_files_shows_them_live_and_on_replay() {
        let record = |id: &str, path: &str, more: u64| {
            json!({"call_id": id, "more": more, "files": [{
                "path": path, "single_side": false,
                "hunks": [{"old": 7, "new": 7, "lines": ["-old", "+new"]}]
            }]})
        };
        let steps = [
            (
                "c",
                "exec_command",
                json!({"cmd": "sed -i s/old/new/ a.rs"}),
                record("c", "a.rs", 2),
                "Process running with session ID 3\nOutput:\n",
            ),
            (
                "p",
                "write_stdin",
                json!({"session_id": 3}),
                record("p", "b.rs", 0),
                "Process exited with code 0\nOutput:\n",
            ),
        ];
        let mut live = View::new();
        let mut entries = Vec::new();
        for (id, name, input, record, output) in steps {
            use manifatura::{Entry, Record};
            let mut add = |record| entries.push(Entry::new(None, record));
            live.apply(&Event::ActionStarted {
                turn: "t".into(),
                call_id: id.into(),
                name: name.into(),
                input: input.clone(),
            });
            live.apply(&Event::Custom {
                entry: "e".into(),
                call_id: None,
                turn: "t".into(),
                kind: crate::tools::patch::KIND.into(),
                data: record.clone(),
            });
            live.apply(&Event::ActionResult {
                turn: "t".into(),
                call_id: id.into(),
                name: name.into(),
                outcome: Ok(crate::ui::tool_result(output, false)),
                sent: crate::ui::tool_result(output, false),
                duration_ms: 0,
            });
            let call = Content::ToolCall {
                id: id.into(),
                name: name.into(),
                input,
            };
            let result = Content::ToolResult {
                call_id: id.into(),
                output: output.into(),
                is_error: false,
            };
            add(Record::Message {
                message: Message::new(Role::Assistant, vec![call]),
            });
            add(Record::Custom {
                kind: crate::tools::patch::KIND.into(),
                data: record,
            });
            add(Record::Message {
                message: Message::new(Role::Tool, vec![result]),
            });
        }
        let messages: Vec<Message> = entries
            .iter()
            .filter_map(|entry| match &entry.record {
                manifatura::Record::Message { message } => Some(message.clone()),
                _ => None,
            })
            .collect();
        let mut replayed = View::new();
        replayed.recall_edits(&entries);
        replayed.replay(&messages);
        let changes = BTreeMap::from([("a.rs".into(), (1, 1)), ("b.rs".into(), (1, 1))]);
        for mut view in [live, replayed] {
            let mut items = view.take_committed();
            assert_eq!(items.len(), 1, "the wait shows nothing of its own");
            assert!(!items[0].joins());
            assert_eq!(
                shown(items.remove(0), false),
                [
                    "",
                    "Ran sed -i s/old/new/ a.rs",
                    "Edited a.rs +1 −1",
                    "7 - old",
                    "7 + new",
                    "",
                    "Edited b.rs +1 −1",
                    "7 - old",
                    "7 + new",
                    "⋯ 2 other files changed",
                ]
            );
            assert_eq!(view.changes(), &changes);
        }
    }

    #[test]
    fn a_long_diff_stops_after_twenty_rows_until_it_is_opened() {
        let lines: String = (1..=30).map(|i| format!("+line {i}\n")).collect();
        let patch = format!("*** Add File: a\n{lines}*** Add File: b\n+one\n+two");
        let tool = ToolOutput {
            name: "apply_patch".into(),
            details: tool_details("apply_patch", &json!({"input": patch})),
            ..Default::default()
        };
        let item = Item::Tool(Arc::new(tool));
        let rows = item.rows(80);
        assert!(
            rows[1..]
                .iter()
                .filter(|row| !row.line.spans.is_empty())
                .all(|row| row.fold)
        );
        let rows = squash(&rows);
        assert_eq!(rows[21], "+ line 20");
        assert_eq!(
            rows[22..],
            ["⋯ 12 more changed lines in 1 more file · Enter shows all"]
        );
        let open = item.open_rows(80);
        assert!(!open.iter().any(|row| row.fold));
        assert_eq!(squash(&open).last().unwrap(), "+ two");
    }

    #[test]
    fn the_words_that_changed_in_a_line_stand_out() {
        let patch = "*** Update File: a\n-let count = 5;\n+let count = 10;\n-gone\n+unlike it";
        let item = Item::Tool(Arc::new(ToolOutput {
            name: "apply_patch".into(),
            details: tool_details("apply_patch", &json!({"input": patch})),
            ..Default::default()
        }));
        let diff = theme().diff();
        let strong = |line: &Line| -> String {
            let side = if line.to_string().contains("- ") {
                diff.removed
            } else {
                diff.added
            };
            line.spans
                .iter()
                .filter(|span| span.style == side.code.patch(side.changed))
                .map(|span| span.content.as_ref())
                .collect()
        };
        let lines = item.lines(80);
        assert_eq!(strong(&lines[2]), "5");
        assert_eq!(strong(&lines[3]), "10");
        assert_eq!(strong(&lines[4]), "", "too different to compare");
    }

    #[test]
    fn resolved_patch_context_is_identical_live_and_on_replay() {
        assert_patch_parity(false, "ok");
    }

    #[test]
    fn failed_patch_is_identical_live_and_on_replay_without_counting_changes() {
        assert_patch_parity(true, "patch did not apply");
    }

    /// A call shown live, then read back from its session: both show the same, and leave the same plan and
    /// files changed.
    fn assert_live_matches_replay(name: &str, input: Value, output: &str, is_error: bool) {
        let mut live = View::new();
        live.apply(&Event::ActionStarted {
            turn: "t".into(),
            call_id: "c".into(),
            name: name.into(),
            input: input.clone(),
        });
        live.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "c".into(),
            name: name.into(),
            outcome: Ok(crate::ui::tool_result(output, is_error)),
            sent: crate::ui::tool_result(output, is_error),
            duration_ms: 0,
        });
        live.apply(&Event::TurnCompleted {
            turn: "t".into(),
            result: Err(manifatura::Error::Aborted),
            usage: Default::default(),
        });
        let mut replayed = View::new();
        replayed.replay(&[
            Message::new(
                Role::Assistant,
                vec![Content::ToolCall {
                    id: "c".into(),
                    name: name.into(),
                    input,
                }],
            ),
            Message::new(
                Role::Tool,
                vec![Content::ToolResult {
                    call_id: "c".into(),
                    output: output.into(),
                    is_error,
                }],
            ),
        ]);
        // A session read back does not know how long a subagent took: its time is left out of both.
        let timeless = |row: String| {
            row.split(' ')
                .filter(|word| {
                    !(word.len() > 1
                        && word.ends_with('s')
                        && word[..word.len() - 1].chars().all(|c| c.is_ascii_digit()))
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let shown = |view: &mut View| -> Vec<String> {
            view.take_committed()
                .iter()
                .filter(|item| !matches!(item, Item::Notice(..)))
                .flat_map(|item| squash(&item.lines(80)))
                .map(timeless)
                .collect()
        };
        assert_eq!(
            shown(&mut live),
            shown(&mut replayed),
            "{name} ({is_error})"
        );
        assert_eq!(live.plan(), replayed.plan(), "{name} ({is_error})");
        assert_eq!(live.changes(), replayed.changes(), "{name} ({is_error})");
    }

    #[test]
    fn only_what_leaves_something_out_folds() {
        let folds = |rows: Vec<Row>| rows.iter().any(|row| row.fold);
        assert!(!folds(Item::answer("an answer").rows(80)));
        assert!(!folds(Item::User("a question".into()).rows(80)));
        let tool = |name: &str, output: &str, is_error| {
            Item::Tool(Arc::new(ToolOutput {
                name: name.into(),
                output: output.into(),
                is_error,
                details: tool_details(
                    name,
                    &json!({"plan": [{"step": "Read", "status": "completed"}]}),
                ),
                ..Default::default()
            }))
        };
        assert!(folds(tool("skill", "why\nand more", true).rows(80)));
        assert!(!folds(tool("skill", "why", true).rows(80)), "all shown");
        assert!(!folds(tool("update_plan", "Plan updated", false).rows(80)));
        // A run of work always opens to its calls.
        assert!(folds(work::head(&[tool("skill", "", false)], 80, false)));
    }

    #[test]
    fn every_kind_of_call_shows_the_same_live_and_read_back() {
        let plan = json!({"plan": [{"step": "Read", "status": "completed"}, {"step": "Fix", "status": "in_progress"}]});
        let patch =
            json!({"input": "*** Begin Patch\n*** Update File: a.rs\n-old\n+new\n*** End Patch"});
        for is_error in [false, true] {
            assert_live_matches_replay("update_plan", plan.clone(), "Plan updated", is_error);
            assert_live_matches_replay("apply_patch", patch.clone(), "done", is_error);
            assert_live_matches_replay(
                "read",
                json!({"path": "a.rs"}),
                "1\tfn main() {}",
                is_error,
            );
            assert_live_matches_replay(
                "grep",
                json!({"pattern": "main", "path": "src"}),
                "a.rs:1",
                is_error,
            );
            assert_live_matches_replay(
                "exec_command",
                json!({"cmd": "cargo test"}),
                "exit code 0",
                is_error,
            );
            assert_live_matches_replay(
                "task",
                json!({"agent": "explore", "prompt": "Look"}),
                "Found it.",
                is_error,
            );
        }
    }

    #[test]
    fn a_running_subagent_with_one_call_says_one_call() {
        let mut view = View::new();
        view.apply(&Event::ActionStarted {
            turn: "t".into(),
            call_id: "c".into(),
            name: "task".into(),
            input: json!({"agent": "explore", "prompt": "Look"}),
        });
        view.apply(&Event::ActionLog {
            turn: "t".into(),
            call_id: "c".into(),
            text: "read a.rs".into(),
        });
        view.running[0].started -= std::time::Duration::from_secs(2);
        let lines = squash(&view.running_lines(80, 0)).join("\n");
        assert!(lines.contains("1 call ·"), "{lines}");
    }

    fn assert_patch_parity(is_error: bool, output: &str) {
        let input =
            json!({"input":"*** Begin Patch\n*** Update File: main.rs\n-old\n+new\n*** End Patch"});
        let record = json!({"call_id":"p","files":[{"path":"main.rs","single_side":false,"hunks":[{
            "old":42,"new":42,"lines":[" preserved", "-old", "+new"]
        }]}]});
        let mut view = View::new();
        view.apply(&Event::ActionStarted {
            turn: "t".into(),
            call_id: "p".into(),
            name: "apply_patch".into(),
            input: input.clone(),
        });
        // The wrapper records a diff only when the patch applied; it comes before the result.
        if !is_error {
            view.apply(&Event::Custom {
                entry: "e".into(),
                call_id: None,
                turn: "t".into(),
                kind: crate::tools::patch::KIND.into(),
                data: record.clone(),
            });
        }
        view.apply(&Event::ActionResult {
            turn: "t".into(),
            call_id: "p".into(),
            name: "apply_patch".into(),
            outcome: Ok(crate::ui::tool_result(output, is_error)),
            sent: crate::ui::tool_result(output, is_error),
            duration_ms: 0,
        });
        let item = view.take_committed().remove(0);
        let live = squash(&item.lines(80));
        assert_eq!(
            squash(&item.open_lines(80))
                .iter()
                .any(|row| row == "42 preserved"),
            !is_error
        );
        let expected_changes = if is_error {
            BTreeMap::new()
        } else {
            BTreeMap::from([("main.rs".into(), (1, 1))])
        };
        assert_eq!(view.changes(), &expected_changes);
        let call = Message::new(
            Role::Assistant,
            vec![Content::ToolCall {
                id: "p".into(),
                name: "apply_patch".into(),
                input,
            }],
        );
        let result = Message::new(
            Role::Tool,
            vec![Content::ToolResult {
                call_id: "p".into(),
                output: output.into(),
                is_error,
            }],
        );
        use manifatura::{Entry, Record};
        let mut records = vec![
            Record::Message { message: call },
            Record::Message { message: result },
        ];
        if !is_error {
            records.push(Record::Custom {
                kind: crate::tools::patch::KIND.into(),
                data: record,
            });
        }
        let mut entries: Vec<Entry> = Vec::new();
        for record in records {
            let parent = entries.last().map(|e| e.id.clone());
            entries.push(Entry::new(parent, record));
        }
        let persisted = serde_json::to_vec(&entries).unwrap();
        let entries: Vec<Entry> = serde_json::from_slice(&persisted).unwrap();
        let mut resumed = View::new();
        resumed.recall_edits(&entries);
        resumed.replay(&Entry::history(&entries));
        assert_eq!(squash(&resumed.take_committed()[0].lines(80)), live);
        assert_eq!(resumed.changes(), &expected_changes);
    }

    #[test]
    fn a_wide_patch_shows_both_sides() {
        let patch = "*** Update File: a\n-古\n+new\n+extra\n context\n-old\n@@\n+one\n+two\n*** Add File: b\n+last";
        let tool = ToolOutput {
            name: "apply_patch".into(),
            details: tool_details("apply_patch", &json!({"input": patch})),
            ..Default::default()
        };
        let item = Item::Tool(Arc::new(tool));
        let rows = item.lines(159)[1..].to_vec();
        assert_eq!(
            squash(&rows),
            [
                "Edited a +4 −2",
                "- 古 + new",
                "+ extra",
                "context context",
                "- old",
                "⋯",
                "+ one",
                "+ two",
                "",
                "Edited b +1 −0",
                "+ last",
            ]
        );
        assert_eq!(rows[1].width(), 159);
        let narrow = squash(&item.lines(158));
        assert_eq!(narrow[2..4], ["- 古", "+ new"]);
    }

    #[test]
    fn a_plan_shows_its_steps() {
        let plan = json!({"plan": [
            {"step": "Read the code", "status": "completed"},
            {"step": "Fix the bug", "status": "in_progress"},
            {"step": "Run the tests", "status": "pending"}
        ]});
        let lines = finished("update_plan", plan, "Plan updated");
        assert_eq!(
            lines[1..],
            [
                "Plan 1 of 3 steps",
                "✓ Read the code",
                "● Fix the bug",
                "○ Run the tests",
            ]
        );
    }

    #[test]
    fn a_finished_turn_ticks_the_step_its_plan_left_in_progress() {
        let mut view = View::new();
        let turn = "t".to_owned();
        view.apply(&Event::TurnStarted { turn: turn.clone() });
        let plan = json!({"plan": [
            {"step": "Read the code", "status": "completed"},
            {"step": "Explain it", "status": "in_progress"}
        ]});
        view.apply(&Event::ActionStarted {
            turn: turn.clone(),
            call_id: "1".into(),
            name: "update_plan".into(),
            input: plan,
        });
        view.apply(&Event::ActionResult {
            turn: turn.clone(),
            call_id: "1".into(),
            name: "update_plan".into(),
            outcome: Ok(crate::ui::tool_result("Plan updated", false)),
            sent: crate::ui::tool_result("Plan updated", false),
            duration_ms: 0,
        });
        view.apply(&Event::TurnCompleted {
            turn,
            result: Ok(manifatura::TurnStatus::Completed),
            usage: Usage::default(),
        });
        let items = view.take_committed();
        let last = items.iter().rev().find(|i| i.is_plan()).expect("a plan");
        assert_eq!(
            squash(&last.lines(60))[1..],
            ["Plan 2 of 2 steps", "✓ Read the code", "✓ Explain it"]
        );
        assert!(
            view.plan()
                .iter()
                .all(|step| step.status == plan::Status::Completed)
        );
    }

    #[test]
    fn events_become_items() {
        let mut view = View::new();
        let turn = "t".to_owned();
        view.apply(&Event::TurnStarted { turn: turn.clone() });
        view.apply(&Event::TextDelta {
            turn: turn.clone(),
            text: "Let me look.".into(),
        });
        assert_eq!(view.activity, Activity::Generating);
        assert_eq!(squash(&view.live_rows(40, 10)), ["ρ Let me look."]);
        view.apply(&Event::MessageAppended {
            entry: "e".into(),
            turn: turn.clone(),
            message: Message::assistant("Let me look."),
            call: None,
        });
        view.apply(&Event::ActionStarted {
            turn: turn.clone(),
            call_id: "1".into(),
            name: "grep".into(),
            input: json!({ "pattern": "fn main" }),
        });
        assert_eq!(view.activity, Activity::Running);
        view.apply(&Event::ActionResult {
            turn: turn.clone(),
            call_id: "1".into(),
            name: "grep".into(),
            outcome: Ok(crate::ui::tool_result(
                "src/main.rs:1: fn main() {\nsrc/bin.rs:3: fn main() {",
                false,
            )),
            sent: crate::ui::tool_result(
                "src/main.rs:1: fn main() {\nsrc/bin.rs:3: fn main() {",
                false,
            ),
            duration_ms: 0,
        });
        view.apply(&Event::TurnCompleted {
            turn,
            result: Err(manifatura::Error::Model(manifatura::ProviderError::new(
                manifatura::ErrorKind::Server,
                "boom",
            ))),
            usage: Usage::default(),
        });
        let items = view.take_committed();
        assert_eq!(items[0], Item::answer("Let me look."));
        assert!(items[1].joins());
        assert_eq!(
            items[2],
            Item::Notice(Level::Error, "error: model call failed: boom".into())
        );
        assert!(!view.is_busy());
        assert_eq!(shown(items[1].clone(), false), ["", "Searched for fn main"]);
        assert_eq!(
            shown(items[1].clone(), true),
            [
                "",
                "▾ Searched for fn main",
                "src/main.rs:1: fn main() {",
                "src/bin.rs:3: fn main() {"
            ]
        );
    }

    #[test]
    fn streamed_sections_match_replay_at_narrow_widths() {
        let mut view = View::new();
        let mut rows = Vec::new();
        let parts = [
            "Intro.\n\n",
            "## Checks\n\n",
            "- One long item that wraps\n- Two",
        ];
        for part in parts {
            view.apply(&Event::TextDelta {
                turn: "t".into(),
                text: part.into(),
            });
            rows.extend(
                view.take_committed()
                    .into_iter()
                    .flat_map(|item| item.rows(18)),
            );
        }
        rows.extend(super::super::App::transcript_preview(
            &[],
            &view,
            18,
            Line::default(),
            0,
        ));
        assert_eq!(rows, Item::answer(&parts.concat()).rows(18));
        assert_eq!(rows[1].line.spans[0].content, "ρ");
        assert_eq!(rows[1].line.spans[0].style.bg, Some(theme().answer));
        assert_eq!(rows[1].line.spans[2].style.fg, Some(theme().text));
        assert_eq!(rows[3].line.spans[2].style.fg, Some(theme().bright));
    }

    #[test]
    fn streamed_paragraphs_share_the_same_padding_as_a_replayed_reply() {
        let mut view = View::new();
        view.apply(&Event::TextDelta {
            turn: "t".into(),
            text: "First.\n\nSecond.".into(),
        });
        let mut rows = view.take_committed()[0].rows(40);
        rows.extend(view.live_rows(40, usize::MAX));
        assert_eq!(rows, Item::answer("First.\n\nSecond.").rows(40));
        assert_eq!(squash(&rows), ["", "ρ First.", "", "Second."]);
    }

    #[test]
    fn distinct_messages_have_the_same_spacing_live_and_on_replay() {
        let blocks = [
            ("Looking.", Some(Phase::Commentary)),
            (" \n", Some(Phase::Commentary)),
            ("Still looking.", Some(Phase::Commentary)),
            ("Done.", Some(Phase::FinalAnswer)),
        ];
        let message = Message::new(
            Role::Assistant,
            blocks
                .iter()
                .map(|&(text, phase)| Content::Text {
                    text: text.into(),
                    phase,
                })
                .collect(),
        );
        let appended = Event::MessageAppended {
            entry: "e".into(),
            turn: "t".into(),
            message: message.clone(),
            call: None,
        };
        let rows = |view: &mut View| {
            view.take_committed()
                .into_iter()
                .flat_map(|item| item.rows(40))
                .collect::<Vec<_>>()
        };

        let mut replay = View::new();
        replay.replay(&[message]);
        let replayed = rows(&mut replay);
        assert_eq!(
            squash(&replayed),
            ["", "ρ Looking.", "", "ρ Still looking.", "", "ρ Done."]
        );

        let mut streamed = View::new();
        for (text, phase) in blocks {
            streamed.apply(&Event::MessageStarted {
                turn: "t".into(),
                phase,
            });
            streamed.apply(&Event::TextDelta {
                turn: "t".into(),
                text: text.into(),
            });
        }
        let mut live = rows(&mut streamed);
        let committed_len = live.len();
        live.extend(super::super::App::transcript_preview(
            &[],
            &streamed,
            40,
            Line::default(),
            0,
        ));
        assert_eq!(live, replayed);
        streamed.apply(&appended);
        assert_eq!(rows(&mut streamed), replayed[committed_len..]);

        let mut non_streamed = View::new();
        non_streamed.apply(&appended);
        assert_eq!(rows(&mut non_streamed), replayed);
    }

    #[test]
    fn replies_reach_the_scrollback_as_they_stream() {
        let mut view = View::new();
        let turn = "t".to_owned();
        let delta = |view: &mut View, text: &str, reasoning: bool| {
            let text = text.to_owned();
            let turn = turn.clone();
            view.apply(&match reasoning {
                true => Event::ReasoningDelta { turn, text },
                false => Event::TextDelta { turn, text },
            });
        };
        // Reasoning is not shown while it goes on.
        delta(&mut view, "First thought.\nSecond", true);
        delta(&mut view, " thought.\nThird", true);
        assert!(view.take_committed().is_empty());
        assert!(view.live_rows(40, 10).is_empty());
        // Once the answer starts it goes to the scrollback whole; the answer goes in paragraph by paragraph, not
        // inside a code block.
        delta(&mut view, "One.\n\n```\na\n\nb\n", false);
        let items = view.take_committed();
        let thought = "First thought.\nSecond thought.\nThird";
        assert_eq!(
            items,
            [
                Item::Reasoning {
                    text: thought.into(),
                    seconds: Some(0)
                },
                Item::answer("One.\n\n")
            ]
        );
        // On its own it says nothing there; it is a step of the work around it.
        assert!(items[0].rows(80).is_empty());
        assert_eq!(
            squash(&work::step(&items[0], 7, 80, false)),
            ["thought First thought. 0s"]
        );
        delta(&mut view, "```\nAfter.", false);
        assert_eq!(
            view.take_committed(),
            [Item::Answer {
                text: "```\na\n\nb\n```\n".into(),
                opens: false
            }]
        );
        view.apply(&Event::MessageAppended {
            entry: "e".into(),
            turn: turn.clone(),
            message: Message::assistant("ignored"),
            call: None,
        });
        assert_eq!(
            view.take_committed(),
            [Item::Answer {
                text: "After.".into(),
                opens: false
            }]
        );
        assert!(view.live_rows(40, 10).is_empty());
        // Reasoning that ends in a tool call, with no answer, collapses as well.
        delta(&mut view, "Look at the file.", true);
        view.apply(&Event::MessageAppended {
            entry: "e".into(),
            turn,
            message: Message::new(Role::Assistant, Vec::new()),
            call: None,
        });
        assert!(
            matches!(&view.take_committed()[..], [Item::Reasoning { text, .. }] if text == "Look at the file.")
        );
    }

    #[test]
    fn updates_and_answers_share_a_single_accented_label_per_message() {
        let mut view = View::new();
        let turn = "t".to_owned();
        let start = |view: &mut View, phase| {
            view.apply(&Event::MessageStarted {
                turn: turn.clone(),
                phase,
            })
        };
        let text = |view: &mut View, text: &str| {
            view.apply(&Event::TextDelta {
                turn: turn.clone(),
                text: text.into(),
            })
        };
        start(&mut view, Some(Phase::Commentary));
        text(&mut view, "Looking.\n\nStill looking.\n\n");
        start(&mut view, Some(Phase::FinalAnswer));
        text(&mut view, "Done.");
        view.apply(&Event::MessageAppended {
            entry: "e".into(),
            turn: turn.clone(),
            message: Message::assistant("Looking. Done."),
            call: None,
        });
        let items = view.take_committed();
        let lines = |item: &Item| squash(&item.lines(40));
        assert_eq!(lines(&items[0])[1..], ["ρ Looking.", "", "Still looking."]);
        for item in &items {
            let rows = item.rows(40);
            assert_eq!(rows[1].line.spans[0].style, accent().bg(theme().answer));
            assert_eq!(rows[1].text.start, 2);
        }
        assert_eq!(items[1], Item::answer("Done."));
        assert_eq!(lines(&items[1])[1..], ["ρ Done."]);
    }

    fn call(name: &str, input: Value, output: &str, is_error: bool) -> Item {
        let card = CallCard::new(name, &input);
        Item::Tool(Arc::new(card.finish(output, is_error, vec![], None)))
    }

    #[test]
    fn a_run_of_work_is_one_row_that_counts_it() {
        let read = |path: &str| call("read", json!({"path": path}), "x", false);
        let grep = |pattern: &str| call("grep", json!({"pattern": pattern}), "x", false);
        let run = |cmd: &str| {
            let output = "Process exited with code 0\nOutput:\nok\n";
            call("exec_command", json!({"cmd": cmd}), output, false)
        };
        let missing = call(
            "read",
            json!({"path": "AGENTS.md"}),
            "file not found: AGENTS.md. Relative paths resolve against /w.",
            true,
        );
        let mcp = |tool: &str| call(&format!("memento__{tool}"), json!({}), "{}", false);
        let row = |items: &[Item]| squash(&work::head(items, 120, false))[1].clone();

        assert_eq!(
            row(&[read("a"), grep("x"), read("a"), read("b"), grep("y")]),
            "Read 2 files · searched 2 times"
        );
        assert_eq!(
            row(&[grep("x"), run("git log"), missing.clone()]),
            "1 not found · searched once · ran git log"
        );
        assert_eq!(row(&[run("a"), run("b")]), "Ran 2 commands");
        assert_eq!(
            row(&[mcp("context"), mcp("read"), mcp("list"), mcp("read")]),
            "memento context, read ×2, list"
        );
        assert_eq!(row(&[read("a"), mcp("list")]), "Read 1 file · memento list");
        // A call on its own is named, and thoughts alone say nothing.
        assert_eq!(row(&[read("docs/hooks.md")]), "Read docs/hooks.md");
        assert_eq!(
            row(std::slice::from_ref(&missing)),
            "Read AGENTS.md not found"
        );
        assert_eq!(
            squash(&work::step(&missing, 4, 80, false)),
            ["read AGENTS.md not found"]
        );
        let thought = Item::Reasoning {
            text: "Hm.".into(),
            seconds: None,
        };
        assert_eq!(row(&[thought.clone(), run("cargo fmt")]), "Ran cargo fmt");
        assert!(work::head(&[thought], 80, false).is_empty());
        // It is only as long as what joins it.
        let failed = call("exec_command", json!({"cmd": "x"}), "no", true);
        assert_eq!(row(&[run("a"), failed, run("b")]), "Ran a");
        for width in [18, 40] {
            let rows = work::head(&[read("a"), mcp("context"), mcp("list")], width, true);
            assert!(rows.iter().all(|row| row.line.width() <= width));
        }
    }

    #[test]
    fn what_you_would_want_to_see_stays_out_of_the_work() {
        let ok = "Process exited with code 0\nOutput:\n";
        let patch = json!({"input": "*** Begin Patch\n*** Add File: a\n+a\n*** End Patch"});
        for (name, input, output, is_error, joins) in [
            ("read", json!({"path": "a"}), "x", false, true),
            (
                "read",
                json!({"path": "a"}),
                "file not found: a",
                true,
                true,
            ),
            (
                "read",
                json!({"path": "a"}),
                "permission denied",
                true,
                false,
            ),
            ("exec_command", json!({"cmd": "ls"}), ok, false, true),
            (
                "exec_command",
                json!({"cmd": "ls"}),
                "Process exited with code 1\nOutput:\n",
                false,
                false,
            ),
            (
                "exec_command",
                json!({"cmd": "ls"}),
                "Process running with session ID 1\nOutput:\n",
                false,
                false,
            ),
            ("slack__send", json!({}), "{}", false, true),
            ("slack__send", json!({}), "no such channel", true, false),
            ("apply_patch", patch, "done", false, false),
            ("update_plan", json!({"plan": []}), "ok", false, false),
            ("task", json!({"agent": "explore"}), "Found.", false, false),
        ] {
            let item = call(name, input, output, is_error);
            assert_eq!(item.joins(), joins, "{item:?}");
        }
    }

    #[test]
    fn a_streamed_block_waits_for_its_matching_fence() {
        for (open, body, close) in [("~~~~rs", "~~~", "~~~~"), ("````md", "```", "````")] {
            let partial = format!("{open}\n{body}\n\ncode\n");
            assert_eq!(paragraph_end(&partial), 0);
            let finished = format!("{partial}{close}\n");
            assert_eq!(paragraph_end(&format!("{finished}next")), finished.len());
        }
    }

    #[test]
    fn token_counts_are_short() {
        assert_eq!(tokens(850), "850");
        assert_eq!(tokens(12_345), "12.3k");
    }

    #[test]
    fn a_clear_drops_what_was_not_yet_written_and_asks_once_for_a_wipe() {
        let mut view = View::new();
        view.notice(Level::Info, "later message");
        view.clear();
        view.replay(&[Message::user("kept question")]);
        assert!(view.take_cleared());
        assert!(!view.take_cleared());
        let items = view.take_committed();
        assert_eq!(items.len(), 1);
        assert!(matches!(&items[0], Item::User(text) if text == "kept question"));
    }

    #[test]
    fn a_background_command_joins_the_work_once_it_ends_well() {
        let call = |id: &str, name: &str, input: Value| {
            Message::new(
                Role::Assistant,
                vec![Content::ToolCall {
                    id: id.into(),
                    name: name.into(),
                    input,
                }],
            )
        };
        let result = |id: &str, output: &str| {
            Message::new(
                Role::Tool,
                vec![Content::ToolResult {
                    call_id: id.into(),
                    output: output.into(),
                    is_error: false,
                }],
            )
        };
        let mut view = View::new();
        view.replay(&[
            Message::user("run the tests"),
            call("c1", "exec_command", json!({"cmd": "cargo test"})),
            result(
                "c1",
                "Process running with session ID 3\nOutput:\nstarting\n",
            ),
            Message::system_note(
                "Background command 3 (`cargo test`) exited with code 0. Call write_stdin with session_id 3 to read the rest of its output.",
            ),
            call("poll", "write_stdin", json!({"session_id": 3})),
            result("poll", "Process exited with code 0\nOutput:\ntest a ... ok\n"),
            call("c2", "grep", json!({"pattern": "fn main"})),
            result("c2", "src/main.rs:1:fn main() {}"),
            Message::assistant("All pass."),
        ]);
        let items = view.take_committed();
        assert_eq!(items.len(), 4, "{items:?}");
        assert_eq!(
            squash(&work::head(&items[1..], 80, true))[1..],
            ["▾ Searched once · ran cargo test"]
        );
        let step = squash(&work::step(&items[1], 6, 80, true));
        assert_eq!(step, ["▾ run cargo test", "starting", "test a ... ok"]);
    }

    #[test]
    fn a_message_joined_partway_shows_whole_once_stored() {
        let text = |t: &str| Content::Text {
            text: t.into(),
            phase: None,
        };
        let mut view = View::new();
        view.follow(&[Message::new(Role::User, vec![text("hi")])]);
        // The message's first deltas went by before the screen joined.
        view.apply(&Event::TextDelta {
            turn: "t".into(),
            text: "…and the end".into(),
        });
        assert!(view.is_busy());
        view.apply(&Event::MessageAppended {
            entry: "e".into(),
            turn: "t".into(),
            message: Message::new(Role::Assistant, vec![text("The start, and the end")]),
            call: None,
        });
        let shown = format!("{:?}", view.take_committed());
        assert!(shown.contains("The start, and the end"), "{shown}");
        assert!(!shown.contains("…and the end"), "{shown}");

        // The next message streams as usual.
        view.apply(&Event::MessageStarted {
            turn: "t".into(),
            phase: None,
        });
        view.apply(&Event::TextDelta {
            turn: "t".into(),
            text: "Streamed whole.".into(),
        });
        view.apply(&Event::MessageAppended {
            entry: "e".into(),
            turn: "t".into(),
            message: Message::new(Role::Assistant, vec![text("Streamed whole.")]),
            call: None,
        });
        let shown = format!("{:?}", view.take_committed());
        assert_eq!(shown.matches("Streamed whole.").count(), 1, "{shown}");
    }

    #[test]
    fn events_the_joined_conversation_holds_show_nothing_more() {
        let text = |t: &str| Content::Text {
            text: t.into(),
            phase: None,
        };
        let turn = || "t".to_string();
        let call = Content::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            input: serde_json::json!({"path": "f.txt"}),
        };
        let first = Message::new(Role::Assistant, vec![text("Reading it."), call.clone()]);
        let held = [
            Message::new(Role::User, vec![text("hi")]),
            first.clone(),
            Message::new(
                Role::Tool,
                vec![Content::ToolResult {
                    call_id: "c1".into(),
                    output: "contents".into(),
                    is_error: false,
                }],
            ),
        ];
        let mut view = View::new();
        view.follow(&held);
        // Events the conversation read already holds, still in the receiver.
        for event in [
            Event::MessageStarted {
                turn: turn(),
                phase: None,
            },
            Event::TextDelta {
                turn: turn(),
                text: "Reading it.".into(),
            },
            Event::MessageAppended {
                entry: "e".into(),
                turn: turn(),
                message: first,
                call: None,
            },
            Event::ActionStarted {
                turn: turn(),
                call_id: "c1".into(),
                name: "read".into(),
                input: serde_json::json!({"path": "f.txt"}),
            },
            Event::ActionResult {
                turn: turn(),
                call_id: "c1".into(),
                name: "read".into(),
                outcome: Ok(crate::ui::tool_result("contents", false)),
                sent: crate::ui::tool_result("contents", false),
                duration_ms: 0,
            },
        ] {
            view.apply(&event);
        }
        assert!(view.take_committed().is_empty());

        // The first new one ends the replay; the message after it streams as usual.
        for reply in ["It says contents.", "Anything else?"] {
            view.apply(&Event::MessageStarted {
                turn: turn(),
                phase: None,
            });
            view.apply(&Event::TextDelta {
                turn: turn(),
                text: reply.into(),
            });
            view.apply(&Event::MessageAppended {
                entry: "e".into(),
                turn: turn(),
                message: Message::new(Role::Assistant, vec![text(reply)]),
                call: None,
            });
        }
        let shown = format!("{:?}", view.take_committed());
        assert_eq!(shown.matches("It says contents.").count(), 1, "{shown}");
        assert_eq!(shown.matches("Anything else?").count(), 1, "{shown}");
        assert!(!shown.contains("Reading it."), "{shown}");
    }
}
