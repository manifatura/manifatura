//! What the screen shows of a session: finished items, retained in the transcript, and the
//! live part (the reply as it streams, the tools running) redrawn below them. It is fed manifatura's session
//! events only.
//!
//! Everything in a turn is a block ([`super::block`]): you, each call under its kind (`read`, `search`, `edit`,
//! `run`, a subagent's name, an MCP server's), and the answer. Reads, searches and finds made back to back
//! merge into one block, a row per call. Updates between calls are a line led by `ρ`, outside any block.

mod exec;
mod patch;
pub(crate) mod plan;
#[cfg(test)]
mod preview;
mod tool;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

use manifatura::{Content, Error, Event, Message, Phase, Role};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use self::exec::{exec_exit, exec_facts, exec_session, exec_tail};
pub(crate) use self::tool::ToolKind;
use super::block::{self, Block, Status};
use super::row::{Break, Fold, Row, Text};
use super::tasks::duration;
use super::text::{markdown, markdown_text, plain, plain_text};
pub(crate) use super::theme::{accent, dim};
use super::theme::{bright, text, theme};

/// The user band has its own padding. Give a new reply after work another
/// clear row, both while streaming and when replaying the conversation.
pub(super) fn reply_gap(previous: &[Item]) -> bool {
    matches!(
        previous.last(),
        Some(
            Item::Tool(_)
                | Item::Explored(_)
                | Item::Update { .. }
                | Item::Reasoning { .. }
                | Item::Notice(..)
        )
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
    /// Reasoning, whole, with how long it went on when that is known.
    Reasoning {
        text: String,
        seconds: Option<u64>,
    },
    Tool(Arc<ToolOutput>),
    /// Reads and searches made back to back.
    Explored(Vec<Arc<ToolOutput>>),
    Notice(Level, String),
    /// What a turn came to, under it: its model, time, speed and cost.
    Facts(String),
}

impl Item {
    /// Consecutive completed batches share a summary even if a frame was drawn between them.
    pub(super) fn merge_exploration(&mut self, next: &Self) -> bool {
        if let (Self::Explored(previous), Self::Explored(batch)) = (self, next)
            && previous
                .first()
                .is_some_and(|c| c.verbosity == Verbosity::Normal)
            && batch
                .first()
                .is_some_and(|c| c.verbosity == Verbosity::Normal)
        {
            previous.extend(batch.iter().cloned());
            return true;
        }
        false
    }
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
    /// How much of it the scrollback shows.
    verbosity: Verbosity,
    /// Original exec call id, shared by in-place updates to a background command.
    command_id: Option<String>,
    command_started: Option<Instant>,
    /// Last output available when a background exit arrives before its final poll.
    exit_tail: Vec<String>,
}

/// Whether a call only looks: reads and searches, which the transcript groups.
fn looks(name: &str) -> bool {
    ToolKind::of(name).looks()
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

/// How many lines of one call's output show when verbose; a read of a large file stops there.
const FULL_LINES: usize = 200;

pub(crate) use crate::paths::Verbosity;

impl ToolOutput {
    /// A read of a file that isn't there: a miss while looking around, not a failure.
    fn missed(&self) -> bool {
        self.name == "read" && self.is_error && self.output.starts_with("file not found")
    }

    /// The call's output lines, cut to `FULL_LINES`, for a verbose block.
    fn full(&self, inner: usize) -> Vec<Line<'static>> {
        let text = self.output.replace('\t', "    ");
        let lines: Vec<&str> = text.trim_end().lines().collect();
        let style = super::theme::text();
        let mut out = Vec::new();
        for line in lines.iter().take(FULL_LINES) {
            out.extend(plain(line, inner, style));
        }
        if lines.len() > FULL_LINES {
            out.push(Line::styled(
                format!("⋯ {} more lines", lines.len() - FULL_LINES),
                dim(),
            ));
        }
        out
    }

    /// What the block's first row says after its kind.
    fn target(&self) -> Vec<Span<'static>> {
        match (self.name.as_str(), mcp_name(&self.name)) {
            ("update_plan", _) => {
                let Details::Plan(steps) = &self.details else {
                    return Vec::new();
                };
                let done = steps
                    .iter()
                    .filter(|step| step.status == plan::Status::Completed)
                    .count();
                vec![Span::raw(format!("{done} of {} steps", steps.len()))]
            }
            (_, Some((_, tool))) => {
                let label = if self.verbosity == Verbosity::Normal {
                    mcp_label(&self.name)
                } else {
                    tool
                };
                vec![
                    Span::styled(label.to_owned(), text()),
                    Span::raw(format!(" {}", self.summary)),
                ]
            }
            _ => vec![Span::raw(self.summary.clone())],
        }
    }

    #[cfg(test)]
    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        self.rows(width).into_iter().map(|row| row.line).collect()
    }

    fn rows(&self, width: usize) -> Vec<Row> {
        let folded = || {
            let (block, more) = self.block(width);
            Fold {
                shown: block.rows(width),
                more,
            }
            .rows()
        };
        let Details::Patch(files) = &self.details else {
            return folded();
        };
        if files.is_empty() {
            return folded();
        }
        let mut out = Vec::new();
        if self.is_error {
            out.extend(folded());
        }
        for file in files {
            let collapsed = self.verbosity == Verbosity::Normal && !self.is_error;
            if !collapsed && !out.is_empty() {
                out.push(Row::default());
            }
            let block = file.block(width, theme(), self.is_error, collapsed);
            out.extend(
                Fold {
                    shown: block.rows(width),
                    more: usize::from(collapsed),
                }
                .rows(),
            );
        }
        out
    }

    /// The call as a block: what it did on its first row, what came of it under; and how many rows of what came
    /// of it the block leaves out, which opening it shows.
    fn block(&self, width: usize) -> (Block, usize) {
        let word = kind(&self.name, self.subagent);
        let (facts, failed) = self.facts();
        let status = match (
            self.is_error || failed,
            self.command_started.is_some() || self.background(),
        ) {
            (true, _) => Status::Failed,
            (false, true) => Status::Running,
            (false, false) => Status::Done,
        };
        let verbose = self.verbosity == Verbosity::Verbose;
        let inner = block::inner(width) - if verbose { 0 } else { block::INSET };
        let mut body = Vec::new();
        let mut more = 0;
        match self.name.as_str() {
            _ if self.subagent => {
                if verbose {
                    for call in &self.children {
                        body.extend(plain(&format!("· {call}"), inner, dim()));
                    }
                }
                let report = markdown(self.output.trim(), inner);
                let shown = if verbose { report.len() } else { REPORT_LINES };
                let hidden = report.len().saturating_sub(shown);
                body.extend(report.into_iter().take(shown));
                if hidden > 0 {
                    body.push(Fold::marker(hidden));
                }
                more = hidden + if verbose { 0 } else { self.children.len() };
            }
            "update_plan" => {
                if let Details::Plan(steps) = &self.details {
                    for step in steps {
                        let (text, style) = step.row();
                        body.extend(plain(&text, inner, style));
                    }
                }
            }
            "exec_command" | "write_stdin" if verbose => body = self.full(inner),
            "exec_command" if status == Status::Running => {
                // The live heading refreshes on every tick. Wrap output only when opened.
                more = usize::from(!self.output.is_empty());
            }
            "exec_command" | "write_stdin" => {
                if failed || self.is_error {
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
                        body.push(Line::styled(clip(&line, inner), text()));
                    }
                }
                more = self.full(inner).len().saturating_sub(body.len());
            }
            _ if self.is_error => {
                let first = self.output.lines().find(|l| !l.trim().is_empty());
                body.extend(plain(first.unwrap_or("failed"), inner, text()));
                more = self.full(inner).len().saturating_sub(body.len());
            }
            _ if verbose => body = self.full(inner),
            _ => more = self.full(inner).len(),
        }
        let block = Block::new(word, theme().text, self.target())
            .facts(facts)
            .status(status)
            .body(body);
        let block = if !verbose {
            let verb = match self.name.as_str() {
                "exec_command" if status == Status::Running => "Running",
                "exec_command" => "Ran",
                "write_stdin" => "Input",
                "update_plan" => "Plan",
                _ => word,
            };
            block.quiet().activity(verb)
        } else if self.quiet_command() {
            block.quiet()
        } else {
            block
        };
        (block, more)
    }

    fn quiet_command(&self) -> bool {
        !self.subagent
            && !self.is_error
            && ToolKind::of(&self.name).command()
            && exec_exit(&self.output) == Some(0)
    }

    /// Whether the call left a command running in the background.
    fn background(&self) -> bool {
        ToolKind::of(&self.name).command() && exec_session(&self.output).is_some()
    }

    /// The facts on the block's first row, and whether they say it failed (a command's exit code): what it came to,
    /// then how long it ran when that was a second or more.
    fn facts(&self) -> (String, bool) {
        let (facts, failed) = self.outcome_facts();
        let ran = self
            .seconds
            .filter(|s| *s >= 1 && !self.subagent && self.command_started.is_none());
        match ran {
            Some(seconds) => (join(facts, &duration(seconds)), failed),
            None => (facts, failed),
        }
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
        if self.is_error {
            return (String::new(), false);
        }
        if self.verbosity == Verbosity::Normal
            && let Some(start) = self.command_started
        {
            let elapsed = duration(start.elapsed().as_secs());
            return (
                match exec_session(&self.output) {
                    Some(id) => format!("task {id} · background · {elapsed}"),
                    None => elapsed,
                },
                false,
            );
        }
        match ToolKind::of(&self.name) {
            kind if kind.command() => return exec_facts(&self.output, self.verbosity),
            ToolKind::Patch | ToolKind::Plan => return (String::new(), false),
            _ => {}
        }
        let lines: Vec<_> = self
            .output
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
            .collect();
        if mcp_name(&self.name).is_some() {
            return (
                mcp_result(&lines, self.verbosity == Verbosity::Verbose),
                false,
            );
        }
        (count(&self.name, lines.len()), false)
    }
}

/// How many lines of a subagent's report show in its block, unless verbose.
const REPORT_LINES: usize = 3;

/// The word a call is shown under: an MCP tool under its server, a task under its subagent.
fn kind(name: &str, subagent: bool) -> &str {
    if subagent {
        return name;
    }
    ToolKind::of(name)
        .word()
        .unwrap_or_else(|| mcp_name(name).map_or(name, |(server, _)| server))
}

/// A thought's block: about `target`, and how long it went on when that is known.
fn thought(target: Vec<Span<'static>>, seconds: Option<u64>) -> Block {
    Block::new("thought", grey(), target).facts(seconds.map(duration).unwrap_or_default())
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

/// A path as a row shows it: its directory grey, its name in the row's tone.
fn path_spans(path: &str, crossed: bool) -> Vec<Span<'static>> {
    if crossed {
        return vec![Span::styled(
            path.to_owned(),
            dim().add_modifier(Modifier::CROSSED_OUT),
        )];
    }
    match path.rsplit_once('/') {
        Some((dir, name)) => vec![
            Span::styled(format!("{dir}/"), dim()),
            Span::raw(name.to_owned()),
        ],
        None => vec![Span::raw(path.to_owned())],
    }
}

/// Paths joined with ` · ` while they fit in `room`, then `+3 more`.
fn path_list(paths: &[&str], crossed: bool, room: usize) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (i, path) in paths.iter().enumerate() {
        let sep = if i == 0 { 0 } else { 3 };
        let rest = paths.len() - i - 1;
        let tail = match rest {
            0 => 0,
            n => format!("  +{n} more").width(),
        };
        if i > 0 && used + sep + path.width() + tail > room {
            out.push(Span::styled(format!("  +{} more", paths.len() - i), dim()));
            return out;
        }
        if i > 0 {
            out.push(Span::styled(" · ", dim()));
        }
        out.extend(path_spans(path, crossed));
        used += sep + path.width();
    }
    block::clip_spans(out, room)
}

/// A search's pattern, its runs of spaces made one, then where it looked.
fn pattern_spans(pattern: &str, scope: &str, style: Style) -> Vec<Span<'static>> {
    let pattern = pattern.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = vec![Span::styled(pattern, style)];
    if !scope.is_empty() {
        out.push(Span::styled(format!("  in {scope}"), dim()));
    }
    out
}

/// One row of an explored block: the call's kind, what it looked at, and what it found on the right.
fn look_row(
    label: Span<'static>,
    target: impl FnOnce(usize) -> Vec<Span<'static>>,
    facts: &str,
    inner: usize,
) -> Line<'static> {
    const LABEL: usize = 8;
    // Preserve the target when the result count would crowd it out.
    let (facts, room) = if !facts.is_empty() && inner >= LABEL + facts.width() + 10 {
        (facts, inner - LABEL - facts.width() - 2)
    } else {
        ("", inner.saturating_sub(LABEL))
    };
    let mut spans = vec![Span::styled(
        format!("{:<LABEL$}", label.content),
        label.style,
    )];
    let target = block::clip_spans(target(room), room);
    let used: usize = target.iter().map(|s| s.content.width()).sum();
    spans.extend(target);
    if !facts.is_empty() {
        let gap = inner.saturating_sub(LABEL + used + facts.width());
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(facts.to_owned(), dim()));
    }
    Line::from(block::clip_spans(spans, inner))
}

/// Reads, searches and finds made back to back: one block, a row for each call in the order made. Reads in a
/// row share one, each file once; a file that isn't there is a grey row in its place. `running` are the looks
/// still going, shown last.
fn explored(
    calls: &[Arc<ToolOutput>],
    running: &[&Running],
    width: usize,
    live: bool,
    expanded: bool,
) -> Vec<Row> {
    let theme = theme();
    let inner = block::inner(width);
    let verbose = calls
        .first()
        .is_some_and(|c| c.verbosity == Verbosity::Verbose);
    let compact = !verbose && !live;
    let inner = if compact { inner - 2 } else { inner };
    let pattern_style = if compact {
        text()
    } else {
        Style::new().fg(theme.code)
    };
    let label = |name: &str| {
        if compact {
            Span::styled(ToolKind::of(name).title().unwrap_or("Lookup"), dim())
        } else {
            Span::styled(kind(name, false).to_owned(), text())
        }
    };
    let lines_of = |c: &ToolOutput| c.output.lines().filter(|l| !l.trim().is_empty()).count();

    let mut body = Vec::new();
    let details = verbose || expanded;
    let runs =
        calls.chunk_by(|a, b| a.name == "read" && b.name == "read" && a.missed() == b.missed());
    let mut read = BTreeSet::new();
    let mut missing = BTreeSet::new();
    let (mut finds, mut searches) = (0, 0);
    let mut servers = BTreeSet::new();
    let mut lookups = 0;
    for run in runs {
        let first = &run[0];
        if let Some((server, _)) = mcp_name(&first.name) {
            servers.insert(server);
            lookups += 1;
            if compact && !expanded {
                continue;
            }
            let label = format!("{server} · {}", mcp_label(&first.name));
            let mut row = vec![Span::styled(label, dim())];
            if !first.summary.is_empty() {
                row.push(Span::raw(format!("  {}", first.summary)));
            }
            body.push(Line::from(block::clip_spans(row, inner)));
            if expanded {
                body.extend(first.full(inner));
            }
            continue;
        }
        match first.name.as_str() {
            "read" if first.missed() => missing.extend(run.iter().map(|c| &c.summary)),
            "read" => read.extend(run.iter().map(|c| &c.summary)),
            "glob" => finds += 1,
            _ => searches += 1,
        }
        if compact && !expanded {
            continue;
        }
        let mut paths: Vec<&str> = Vec::new();
        for call in run {
            if !paths.contains(&call.summary.as_str()) {
                paths.push(&call.summary);
            }
        }
        if compact && first.name != "read" {
            let mut spans = vec![label(&first.name), Span::raw("  ")];
            spans.extend(pattern_spans(&first.summary, &first.scope, pattern_style));
            if expanded {
                spans.push(Span::styled(
                    format!("  {}", count(&first.name, lines_of(first))),
                    dim(),
                ));
            }
            body.extend(super::text::wrap(spans, inner, "  "));
        } else {
            let row = if first.missed() {
                look_row(
                    Span::styled("read", dim()),
                    |room| path_list(&paths, true, room),
                    "not found",
                    inner,
                )
            } else if first.name == "read" {
                let facts = if details {
                    count("read", run.iter().map(|c| lines_of(c)).sum())
                } else {
                    String::new()
                };
                look_row(
                    label("read"),
                    |room| path_list(&paths, false, room),
                    &facts,
                    inner,
                )
            } else {
                let facts = if details {
                    count(&first.name, lines_of(first))
                } else {
                    String::new()
                };
                look_row(
                    label(&first.name),
                    |_| pattern_spans(&first.summary, &first.scope, pattern_style),
                    &facts,
                    inner,
                )
            };
            body.push(row);
        }
        if details && !first.missed() {
            for call in run {
                if run.len() > 1 {
                    body.push(Line::styled(clip(&call.summary, inner), bright()));
                }
                body.extend(call.full(inner));
            }
        }
    }
    for call in running {
        let target = match call.card.name.as_str() {
            "read" => path_spans(&call.card.summary, false),
            _ => pattern_spans(&call.card.summary, &call.card.scope, pattern_style),
        };
        body.push(look_row(label(&call.card.name), |_| target, "…", inner));
    }

    let mut facts = Vec::new();
    if !read.is_empty() {
        facts.push(counted(read.len(), "file", "files"));
    }
    if finds > 0 {
        facts.push(counted(finds, "find", "finds"));
    }
    if searches > 0 {
        facts.push(counted(searches, "search", "searches"));
    }
    if !missing.is_empty() {
        facts.push(format!("{} not found", missing.len()));
    }
    let only_mcp = lookups > 0 && lookups == calls.len();
    if lookups > 0 {
        facts.push(if only_mcp {
            counted(lookups, "call", "calls")
        } else {
            counted(lookups, "MCP call", "MCP calls")
        });
    }
    let (word, status) = match live && (verbose || !running.is_empty()) {
        true => ("exploring", Status::Running),
        false if only_mcp => ("looked up", Status::Done),
        false => ("explored", Status::Done),
    };
    let servers = servers.into_iter().collect::<Vec<_>>().join(", ");
    let target = (details && !servers.is_empty())
        .then(|| Span::raw(servers))
        .into_iter()
        .collect();
    let block = Block::new(word, theme.text, target)
        .facts(if compact && !expanded {
            facts.join(", ")
        } else {
            facts.join(" · ")
        })
        .status(status)
        .body(body);
    let block = if compact {
        let verb = if only_mcp { "Looked up" } else { "Explored" };
        block.quiet().activity(verb)
    } else if status == Status::Done {
        block.quiet()
    } else {
        block
    };
    Fold {
        shown: block.rows(width),
        more: if details { 0 } else { calls.len() },
    }
    .rows()
}

/// How many of a command's last lines of output show under it.
pub(super) const TAIL_LINES: usize = 3;

/// Counts of MCP output lines, images, and resources, or a preview of a single line.
fn mcp_result(lines: &[&str], verbose: bool) -> String {
    let images = lines.iter().filter(|l| l.starts_with("[image ")).count();
    let resources = lines.iter().filter(|l| l.starts_with("[resource ")).count();
    let text = lines.len() - images - resources;
    let mut parts = Vec::new();
    match text {
        0 => {}
        1 if images + resources == 0 => {
            let line = lines[0].trim();
            if verbose || (line.width() <= 60 && !line.starts_with(['{', '['])) {
                return line.to_owned();
            }
            parts.push("1 line".to_owned());
        }
        1 => parts.push("1 line".to_owned()),
        n => parts.push(format!("{n} lines")),
    }
    let count = |n: usize, one: &str| (n > 0).then(|| counted(n, one, &format!("{one}s")));
    parts.extend(count(images, "image"));
    parts.extend(count(resources, "resource"));
    if parts.is_empty() {
        return "No output".to_owned();
    }
    parts.join(" · ")
}

/// `head · tail`, or `head` alone.
fn join(head: String, tail: &str) -> String {
    match tail {
        "" => head,
        tail => format!("{head} · {tail}"),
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

/// The grey of facts and hints, as a colour.
fn grey() -> Color {
    let theme = theme();
    theme.dim.unwrap_or(theme.text)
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
        let mut head = tool.block(width).0.lines(width).into_iter().next()?;
        if tool.verbosity == Verbosity::Normal {
            head.spans[0].content = format!("  {}", block::pulse(tick)).into();
        }
        Some(head)
    }
    /// Whether it is a plan's block, which a later one in the same turn replaces.
    pub(crate) fn is_plan(&self) -> bool {
        matches!(self, Item::Tool(tool) if tool.name == "update_plan" && !tool.is_error)
    }

    pub(super) fn is_patch(&self) -> bool {
        matches!(self, Item::Tool(tool) if tool.name == "apply_patch")
    }

    /// Whether Alt-↑↓ stops on it: a block, not an update, a notice or the rest of the answer.
    pub(crate) fn selectable(&self) -> bool {
        match self {
            Item::User(_) | Item::Reasoning { .. } | Item::Tool(_) | Item::Explored(_) => true,
            Item::Answer { opens, .. } => *opens,
            _ => false,
        }
    }

    /// The item opened in place: a call with all its output, reasoning whole.
    #[cfg(test)]
    pub(crate) fn open_lines(&self, width: usize) -> Vec<Line<'static>> {
        self.open_rows(width)
            .into_iter()
            .map(|row| row.line)
            .collect()
    }

    /// The item opened in place, as the transcript holds its rows: a call with all its output, reasoning whole.
    pub(crate) fn open_rows(&self, width: usize) -> Vec<Row> {
        let verbose = |tool: &Arc<ToolOutput>| {
            let mut tool = (**tool).clone();
            tool.verbosity = Verbosity::Verbose;
            Arc::new(tool)
        };
        match self {
            Item::Tool(tool) => Item::Tool(verbose(tool)).rows(width),
            Item::Explored(calls) => std::iter::once(Row::default())
                .chain(explored(calls, &[], width, false, true))
                .collect(),
            Item::Reasoning { text, seconds } => {
                let body = plain_text(text.trim(), block::inner(width), dim());
                let mut out = vec![Row::default()];
                out.extend(thought(Vec::new(), *seconds).text(body).rows(width));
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
            Item::Explored(calls) => calls
                .iter()
                .map(|c| c.summary.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    /// What it is, for a line that names it: `the run block`.
    pub(crate) fn kind(&self) -> String {
        match self {
            Item::User(_) => "your message".into(),
            Item::Answer { .. } => "the answer".into(),
            Item::Reasoning { .. } => "the thought".into(),
            Item::Tool(tool) => format!("the {} block", kind(&tool.name, tool.subagent)),
            Item::Explored(_) => "the explored block".into(),
            _ => "it".into(),
        }
    }

    /// The item as rows, after a blank row that separates it from the one before.
    #[cfg(test)]
    pub(crate) fn lines(&self, width: usize) -> Vec<Line<'static>> {
        self.rows(width).into_iter().map(|row| row.line).collect()
    }

    /// Completed summaries can sit together without joining their selection targets.
    pub(super) fn summary(&self) -> bool {
        match self {
            Self::Explored(calls) => calls
                .first()
                .is_some_and(|c| c.verbosity == Verbosity::Normal),
            Self::Tool(tool) => {
                tool.verbosity == Verbosity::Normal
                    && !tool.is_error
                    && !tool.subagent
                    && tool.name != "update_plan"
                    && tool.command_started.is_none()
                    && (!ToolKind::of(&tool.name).command() || tool.quiet_command())
            }
            _ => false,
        }
    }

    pub(super) fn rows_after(&self, previous: &[Item], width: usize) -> Vec<Row> {
        let mut rows = self.rows(width);
        if self.summary() && previous.last().is_some_and(Item::summary) {
            rows.remove(0);
        } else if matches!(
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
            Item::Reasoning { text, seconds } => {
                let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                let first = first.trim().trim_matches('*').to_owned();
                // Opened, the whole thought shows under the head: more than the head has when it goes on past
                // its first line, or that line is cut.
                let facts = seconds.map(duration).unwrap_or_default();
                let rows = plain_text(text.trim(), inner, dim()).len();
                let cut = "thought  ".len() + first.width() + facts.width() + 2 > inner;
                let more = rows.saturating_sub(usize::from(!cut));
                out.extend(
                    Fold {
                        shown: thought(vec![Span::styled(first, dim())], *seconds).rows(width),
                        more,
                    }
                    .rows(),
                );
            }
            Item::Tool(tool) => out.extend(tool.rows(width)),
            Item::Explored(calls) => out.extend(explored(calls, &[], width, false, false)),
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

/// Known lookups for display grouping. Names are scoped to their server; this has no effect on approvals.
fn mcp_lookup(name: &str) -> Option<&'static str> {
    Some(match mcp_name(name)? {
        ("slack", "slack_search_public" | "slack_search") => "Search",
        ("slack", "slack_read_thread") => "Read thread",
        ("slack", "slack_read_channel") => "Read channel",
        ("KnowledgeBase", "search") => "Search knowledge",
        ("KnowledgeBase", "search_spaces") => "Find spaces",
        ("KnowledgeBase", "get_document") => "Read source",
        ("KnowledgeBase", "get_skill" | "read_skill_file") => "Read skill",
        ("KnowledgeBase", "list_spaces") => "List spaces",
        ("KnowledgeBase", "list_skills") => "List skills",
        ("atlassian", "searchJiraIssuesUsingJql") => "Search Jira",
        ("atlassian", "getJiraIssue") => "Read Jira issue",
        ("atlassian", "getAccessibleAtlassianResources") => "List sites",
        ("atlassian", "executeRead") => "Read",
        ("atlassian", "discover") => "Discover operations",
        ("atlassian", "searchConfluence" | "search") => "Search",
        ("atlassian", "getConfluenceContent") => "Read page",
        _ => return None,
    })
}

fn mcp_label(name: &str) -> &str {
    match mcp_name(name) {
        Some(("KnowledgeBase", "assess_answer")) => "Assess answer",
        Some(("atlassian", "executeWrite")) => "Write",
        Some(("atlassian", "executeDestructive")) => "Destructive operation",
        Some((_, tool)) => mcp_lookup(name).unwrap_or(tool),
        None => name,
    }
}

/// Summarize the target in Normal mode without falling back to dumping MCP argument JSON.
fn display_summary(name: &str, input: &Value, verbosity: Verbosity) -> String {
    if verbosity == Verbosity::Verbose {
        return tool_summary(name, input);
    }
    if let Some((tool, inner)) = through_catalog(name, input) {
        return display_summary(&tool, &inner, verbosity);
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
    tool: String,
    input: Value,
}

impl CallCard {
    fn new(name: &str, input: &Value, verbosity: Verbosity) -> Self {
        let (shown, subagent) = shown_name(name, input);
        Self {
            name: shown,
            subagent,
            summary: display_summary(name, input, verbosity),
            scope: tool_scope(name, input),
            details: tool_details(name, input),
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
            tool: String::new(),
            input: Value::Null,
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
    fn new(call_id: &str, name: &str, input: &Value, verbosity: Verbosity) -> Self {
        Self {
            call_id: call_id.to_owned(),
            card: CallCard::new(name, input, verbosity),
            children: Vec::new(),
            started: Instant::now(),
        }
    }
}

/// The display state of one session.
///
/// A reply goes to the scrollback as it streams, not when it ends: the answer paragraph by paragraph (at blank
/// lines outside code blocks, so its markdown renders as a whole). Reasoning stays live while it goes on, its
/// latest lines showing, and goes to the scrollback as one line once the answer (or a tool call) starts. Only
/// the part still being written is live, so text never moves once it is on the screen.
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
    /// The diffs `apply_patch` recorded, by call id, for replaying its cards.
    edits: HashMap<String, Vec<patch::FileEdit>>,
    /// Reads and searches finished back to back, shown live until something else comes.
    exploring: Vec<Arc<ToolOutput>>,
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
    /// How much of each call the scrollback shows.
    pub(crate) verbosity: Verbosity,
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
            exploring: Vec::new(),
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
            // The app sets its own; a subagent's view shows each call.
            verbosity: Verbosity::Normal,
            planned: false,
        }
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.activity != Activity::Idle
    }

    /// Adds a finished item, after the reads and searches before it.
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
        self.flush_explored();
        self.committed.push(item);
    }

    /// The reads and searches made back to back go to the scrollback as one item.
    fn flush_explored(&mut self) {
        if !self.exploring.is_empty() {
            let calls = std::mem::take(&mut self.exploring);
            let batch = Item::Explored(calls);
            if !self
                .committed
                .last_mut()
                .is_some_and(|last| last.merge_exploration(&batch))
            {
                self.committed.push(batch);
            }
        }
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
            verbosity: self.verbosity,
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
        self.exploring.clear();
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
                self.start_call(Running::new(id, name, input, self.verbosity));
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

    fn start_call(&mut self, call: Running) {
        if self.verbosity == Verbosity::Normal && call.card.name == "exec_command" {
            self.push(Item::Tool(Arc::new(ToolOutput {
                name: call.card.name.clone(),
                summary: call.card.summary.clone(),
                command_id: Some(call.call_id.clone()),
                command_started: Some(call.started),
                ..Default::default()
            })));
        }
        self.running.push(call);
    }

    fn finish_tool(&mut self, call_id: &str, mut tool: ToolOutput) {
        tool.verbosity = self.verbosity;
        if tool.name == "exec_command" {
            tool.command_id = Some(call_id.to_owned());
        }
        self.planned |= tool.name == "update_plan" && !tool.is_error;
        if self.verbosity == Verbosity::Normal && !tool.is_error {
            if tool.name == "exec_command"
                && let Some(session) = exec_session(&tool.output)
            {
                let command = Arc::new(tool);
                self.commands.insert(session, command.clone());
                self.push(Item::Tool(command));
                return;
            }
            if let Details::Stdin { session, wait } = tool.details
                && self.update_command(session, &tool.output)
                && wait
            {
                return;
            }
        }
        tool.command_started = None;
        let local_lookup = looks(&tool.name)
            && (!tool.is_error || (self.verbosity == Verbosity::Verbose && tool.missed()));
        let mcp_lookup = self.verbosity == Verbosity::Normal
            && !tool.is_error
            && mcp_lookup(&tool.name).is_some();
        let looked = !tool.subagent && (local_lookup || mcp_lookup);
        let tool = Arc::new(tool);
        if looked {
            self.exploring.push(tool);
        } else {
            self.push(Item::Tool(tool));
        }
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
            cmd.command_started = None;
        }
        let item = Item::Tool(command.clone());
        if exec_exit(report).is_some() {
            self.commands.remove(&session);
        }
        self.push(item);
        true
    }

    pub(super) fn command_exit(&mut self, session: u32, code: i32, tail: Vec<String>) -> bool {
        if self.verbosity != Verbosity::Normal {
            return false;
        }
        let Some(command) = self.commands.get_mut(&session) else {
            return false;
        };
        let cmd = Arc::make_mut(command);
        cmd.exit_tail = tail;
        cmd.command_started = None;
        let body = cmd
            .output
            .split_once("Output:\n")
            .map_or("", |(_, body)| body);
        cmd.output = format!("Process exited with code {code}\nOutput:\n{body}");
        let item = Item::Tool(command.clone());
        self.push(item);
        true
    }

    pub(crate) fn running_label(&self) -> Option<String> {
        let call = self.running.iter().find(|call| {
            if self.verbosity == Verbosity::Verbose {
                return true;
            }
            match &call.card.details {
                Details::Stdin {
                    session,
                    wait: true,
                } => !self.commands.contains_key(session),
                _ => call.card.name != "exec_command",
            }
        })?;
        let mut label = match (self.verbosity, mcp_name(&call.card.name)) {
            (Verbosity::Normal, Some((server, _))) => {
                format!("{server} · {}", mcp_label(&call.card.name))
            }
            _ => match (
                ToolKind::of(&call.card.name).running(),
                call.card.name.as_str(),
            ) {
                (Some(running), _) => running,
                (None, "explore") => "Exploring",
                (None, other) => other,
            }
            .to_owned(),
        };
        if !call.card.summary.is_empty() {
            label.push(' ');
            label.push_str(&call.card.summary);
        }
        if let Some(latest) = call.children.last() {
            label.push_str(&format!(" · {latest}"));
        }
        if self.running.len() > 1 {
            label.push_str(&format!(" (+{} more)", self.running.len() - 1));
        }
        Some(label)
    }

    /// The calls running now, as blocks: a subagent with its latest calls under it.
    pub(crate) fn running_lines(&self, width: usize) -> Vec<Line<'static>> {
        if self.verbosity == Verbosity::Normal {
            return Vec::new();
        }
        let inner = block::inner(width);
        let mut out = Vec::new();
        // Looks still going are rows of the block the looks before them made.
        let (looking, others): (Vec<&Running>, Vec<&Running>) = self
            .running
            .iter()
            .partition(|call| looks(&call.card.name) && !call.card.subagent);
        if !self.exploring.is_empty() || !looking.is_empty() {
            out.extend(
                explored(&self.exploring, &looking, width, true, false)
                    .into_iter()
                    .map(|row| row.line),
            );
        }
        for call in others {
            if !out.is_empty() {
                out.push(Line::default());
            }
            let word = kind(&call.card.name, call.card.subagent);
            let shown = call.children.len().saturating_sub(LIVE_CHILDREN);
            let body = call.children[shown..]
                .iter()
                .map(|child| Line::styled(clip(child, inner), dim()))
                .collect();
            let mut facts = duration(call.started.elapsed().as_secs());
            if call.card.subagent && !call.children.is_empty() {
                facts = format!(
                    "{} · {facts}",
                    counted(call.children.len(), "call", "calls")
                );
            }
            out.extend(
                Block::new(
                    word,
                    theme().text,
                    vec![Span::raw(call.card.summary.clone())],
                )
                .facts(facts)
                .status(Status::Running)
                .body(body)
                .lines(width),
            );
        }
        out
    }

    /// Ends the reasoning: it goes to the scrollback whole.
    fn collapse_reasoning(&mut self) {
        let reasoning = std::mem::take(&mut self.reasoning);
        let seconds = self
            .thinking_since
            .take()
            .map(|since| since.elapsed().as_secs());
        if self.verbosity == Verbosity::Verbose && !reasoning.trim().is_empty() {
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

    /// Keeps the diffs `apply_patch` recorded in a session's entries, for the next [`replay_with`](Self::replay_with).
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
        self.exploring.clear();
        let mut calls = std::collections::HashMap::new();
        // Each turn's line goes after it: before the next user message, and after the last turn.
        let mut facts = std::mem::take(&mut self.turn_facts).into_iter();
        let mut turns = 0usize;
        for message in messages {
            if message.role == Role::User {
                if turns > 0
                    && let Some(Some(line)) = facts.next()
                {
                    self.flush_explored();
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
                    (Role::User, Content::Text { text, .. })
                        if text != super::WAKE || self.verbosity == Verbosity::Verbose =>
                    {
                        self.push(Item::User(typed(text)))
                    }
                    (Role::Assistant, Content::Thinking { text, .. })
                        if self.verbosity == Verbosity::Verbose && !text.trim().is_empty() =>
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
                        calls.insert(id.clone(), CallCard::new(name, input, self.verbosity));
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
                        if let (Details::Patch(_), Some(files)) =
                            (&card.details, self.edits.get(call_id))
                            && !is_error
                        {
                            card.details = Details::Patch(files.clone());
                        }
                        self.finish_tool(call_id, card.finish(output, *is_error, children, None));
                    }
                    _ => {}
                }
            }
        }
        self.flush_explored();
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
                self.start_call(Running::new(call_id, name, input, self.verbosity));
                self.activity = Activity::Running;
            }
            Event::ActionLog { call_id, text, .. } => {
                if let Some(running) = self.running.iter_mut().find(|r| &r.call_id == call_id) {
                    running.children.push(subagent_call(text));
                }
            }
            Event::Custom { kind, data, .. } if kind == crate::tools::patch::KIND => {
                if let Some((call_id, files)) = patch::recorded(data)
                    && let Some(running) = self
                        .running
                        .iter_mut()
                        .find(|r| r.call_id == call_id && r.card.name == "apply_patch")
                {
                    running.card.details = Details::Patch(files.clone());
                    self.edits.insert(call_id, files);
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
                if self.verbosity == Verbosity::Normal && self.running.is_empty() {
                    self.flush_explored();
                }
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
                self.flush_explored();
                if result.is_ok() {
                    self.finish_plan();
                }
                for call in std::mem::take(&mut self.running) {
                    if call.card.name == "exec_command" && self.verbosity == Verbosity::Normal {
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

    /// The live part: what is being written and not yet in the scrollback (the reasoning's latest lines, the
    /// answer's unfinished paragraph), limited to its last `max` lines.
    pub(crate) fn live_rows(&self, width: usize, max: usize) -> Vec<Row> {
        let mut out = Vec::new();
        if self.verbosity == Verbosity::Verbose && !self.reasoning.trim().is_empty() {
            let inner = block::inner(width);
            let tail: Vec<_> = self
                .reasoning
                .lines()
                .rev()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .take(max.saturating_sub(1))
                .collect();
            let body = tail
                .into_iter()
                .rev()
                .flat_map(|line| plain(line, inner, dim()))
                .collect();
            let seconds = self.thinking_since.map(|since| since.elapsed().as_secs());
            out.extend(
                thought(Vec::new(), seconds)
                    .status(Status::Running)
                    .body(body)
                    .rows(width),
            );
        }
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
        assert_eq!(
            view.running_label().as_deref(),
            Some("Exploring where main is")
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
            view.running_label().as_deref(),
            Some("Exploring where main is · Search fn main")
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
            lines[1].starts_with("◦ explore where main is 2 calls · ") && lines[1].ends_with('s'),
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
        squash(&view.take_committed()[0].lines(80))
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
            ["• Running npm run dev (outside the sandbox) task 3 · background · 0s"]
        );
        let lines = finished(
            "write_stdin",
            json!({"session_id": 3, "chars": "\u{3}"}),
            "Process exited with code 130\nOutput:\n",
        );
        assert_eq!(lines[1], "✗ Input interrupt 3 exit 130");
    }

    #[test]
    fn an_mcp_tool_shows_its_server_and_what_it_returned() {
        let lines = finished(
            "exa__web_search",
            json!({"query": "ratatui"}),
            "first\n[image image/png]\nsecond",
        );
        assert_eq!(lines, ["", "◦ exa web_search ratatui 2 lines · 1 image"]);
        // Through the catalog it shows as the tool it runs.
        let input = json!({"name": "exa__web_search", "input": {"query": "ratatui"}});
        let lines = finished("run_tool", input, "one result");
        assert_eq!(lines, ["", "◦ exa web_search ratatui one result"]);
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

        // Verbose lists them all under the subagent, then its report.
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
        view.verbosity = Verbosity::Verbose;
        view.replay_with(&parent, &mut calls);
        let full: Vec<String> = view
            .take_committed()
            .iter()
            .flat_map(|item| squash(&item.lines(80)))
            .collect();
        let at = |text: &str| {
            full.iter()
                .position(|l| l == text)
                .unwrap_or_else(|| panic!("{text}: {full:?}"))
        };
        assert!(at("▎ · Search fn main") < at("▎ · linear · list_issues bug"));
        assert!(at("▎ · linear · list_issues bug") < at("▎ It is in src/main.rs."));
    }

    #[test]
    fn a_patch_summarizes_each_file() {
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@ fn a\n-    old();\n+    new();\n*** Add File: b.md\n+# B\n*** End Patch";
        let lines = finished(
            "apply_patch",
            json!({"input": patch}),
            "Success. Updated the following files:\nM src/a.rs\nA b.md",
        );
        assert_eq!(
            lines,
            ["", "◦ Edited src/a.rs +1 −1", "◦ Edited b.md +1 −0",]
        );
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
        let folds = |item: Item| item.rows(80).iter().any(|row| row.fold);
        let thought = |text: &str| Item::Reasoning {
            text: text.into(),
            seconds: Some(1),
        };
        assert!(folds(thought("one\ntwo")));
        assert!(!folds(thought("one")), "its head says it all");
        assert!(folds(thought(&"long ".repeat(30))), "its head cuts it");
        assert!(!folds(Item::answer("an answer")));
        assert!(!folds(Item::User("a question".into())));
        let tool = |name: &str, output: &str, verbosity| {
            Item::Tool(Arc::new(ToolOutput {
                name: name.into(),
                output: output.into(),
                details: tool_details(
                    name,
                    &json!({"plan": [{"step": "Read", "status": "completed"}]}),
                ),
                verbosity,
                ..Default::default()
            }))
        };
        assert!(folds(tool("skill", "what it said", Verbosity::Normal)));
        assert!(
            !folds(tool("skill", "", Verbosity::Normal)),
            "nothing to show"
        );
        assert!(
            !folds(tool("skill", "what it said", Verbosity::Verbose)),
            "all shown"
        );
        assert!(!folds(tool(
            "update_plan",
            "Plan updated",
            Verbosity::Normal
        )));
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
        view.verbosity = Verbosity::Verbose;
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
        let lines = squash(&view.running_lines(80)).join("\n");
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
    fn opening_a_patch_shows_all_hunks_as_in_verbose_mode() {
        let patch = "*** Update File: a\n-古\n+new\n+extra\n context\n-old\n@@\n+one\n+two\n+three\n*** Add File: b\n+last";
        let tool = ToolOutput {
            name: "apply_patch".into(),
            details: tool_details("apply_patch", &json!({"input": patch})),
            verbosity: Verbosity::Normal,
            ..Default::default()
        };
        let item = Item::Tool(Arc::new(tool.clone()));
        assert!(item.rows(159)[1].fold);
        let rows = item.open_lines(159)[1..].to_vec();
        assert_eq!(
            squash(&rows),
            [
                "◦ Edited a +5 −2",
                "",
                "- 古 + new",
                "+ extra",
                "context context",
                "- old",
                "",
                "+ one",
                "+ two",
                "+ three",
                "",
                "◦ Edited b +1 −0",
                "",
                "+ last",
            ]
        );
        assert_eq!(rows[2].width(), 159);
        let narrow = item.open_lines(158)[1..].to_vec();
        let verbose = ToolOutput {
            verbosity: Verbosity::Verbose,
            ..tool
        };
        for (width, normal) in [(159, &rows), (158, &narrow)] {
            let full = verbose.lines(width);
            assert_eq!(full.len(), normal.len());
            for (a, b) in full.iter().zip(normal) {
                if !b.to_string().contains("Edited") {
                    assert_eq!(a, b);
                }
            }
        }
        let narrow = squash(&narrow);
        assert!(narrow.iter().any(|s| s == "+ three"));
        assert!(
            !narrow
                .iter()
                .any(|s| s.contains("│") || s.contains("more hunk"))
        );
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
                "◦ Plan 1 of 3 steps",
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
            ["◦ Plan 2 of 2 steps", "✓ Read the code", "✓ Explain it"]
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
        // A search, with the reads and searches after it, is one item once something else comes.
        assert!(matches!(&items[1], Item::Explored(calls) if calls[0].summary == "fn main"));
        assert_eq!(
            items[2],
            Item::Notice(Level::Error, "error: model call failed: boom".into())
        );
        assert!(!view.is_busy());
        assert_eq!(squash(&items[1].lines(60)), ["", "◦ Explored 1 search"]);
        assert_eq!(
            squash(&items[1].open_lines(60)),
            [
                "",
                "◦ Explored 1 search",
                "Search fn main 2 matches",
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
        view.verbosity = Verbosity::Verbose;
        let turn = "t".to_owned();
        let delta = |view: &mut View, text: &str, reasoning: bool| {
            let text = text.to_owned();
            let turn = turn.clone();
            view.apply(&match reasoning {
                true => Event::ReasoningDelta { turn, text },
                false => Event::TextDelta { turn, text },
            });
        };
        // Reasoning stays live, all of it, while it goes on.
        delta(&mut view, "First thought.\nSecond", true);
        delta(&mut view, " thought.\nThird", true);
        assert!(view.take_committed().is_empty());
        assert_eq!(view.live_rows(40, 10).len(), 4);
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
        // In the scrollback it folds to its first line.
        assert_eq!(
            squash(&items[0].lines(80)),
            ["", "▎ thought First thought. 0s"]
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

    #[test]
    fn normal_groups_known_mcp_lookups_in_live_and_replayed_transcripts() {
        let calls = [
            (
                "slack__slack_search_public",
                json!({"keywords":["Push","release"],"filters":"after:2026-12-01"}),
                false,
            ),
            (
                "run_tool",
                json!({"name":"KnowledgeBase__search","input":{"query":"December release"}}),
                false,
            ),
            (
                "KnowledgeBase__search",
                json!({"query":"failed search"}),
                true,
            ),
            (
                "slack__slack_send_message",
                json!({"text":"post body"}),
                false,
            ),
            ("custom__search", json!({"query":"unknown lookup"}), false),
            (
                "KnowledgeBase__assess_answer",
                json!({"answer":"full answer"}),
                false,
            ),
        ];
        let mut live = View::new();
        let mut history = Vec::new();
        for (i, (name, input, is_error)) in calls.into_iter().enumerate() {
            let id = i.to_string();
            let output = if is_error {
                "server failed"
            } else {
                "{\"result\":\"details\"}"
            };
            live.apply(&Event::ActionStarted {
                turn: "t".into(),
                call_id: id.clone(),
                name: name.into(),
                input: input.clone(),
            });
            live.apply(&Event::ActionResult {
                turn: "t".into(),
                call_id: id.clone(),
                name: name.into(),
                outcome: Ok(crate::ui::tool_result(output, is_error)),
                sent: crate::ui::tool_result(output, is_error),
                duration_ms: 0,
            });
            history.push(Message::new(
                Role::Assistant,
                vec![Content::ToolCall {
                    id: id.clone(),
                    name: name.into(),
                    input,
                }],
            ));
            history.push(Message::new(
                Role::Tool,
                vec![Content::ToolResult {
                    call_id: id,
                    output: output.into(),
                    is_error,
                }],
            ));
        }
        let mut replayed = View::new();
        replayed.replay(&history);
        let items = live.take_committed();
        assert_eq!(items, replayed.take_committed());
        let [
            Item::Explored(group),
            Item::Tool(failure),
            Item::Tool(write),
            Item::Tool(unknown),
            Item::Tool(assessment),
        ] = items.as_slice()
        else {
            panic!("expected two grouped lookups followed by separate calls");
        };
        assert_eq!(group.len(), 2);
        let long = Item::Explored(group.iter().cycle().take(6).cloned().collect());
        for lines in [long.lines(100), long.open_lines(100)] {
            assert!(squash(&lines)[1].starts_with("◦ Looked up"));
        }
        let collapsed = squash(&items[0].lines(100)).join("\n");
        assert_eq!(collapsed.trim(), "◦ Looked up 2 calls");
        let expanded = squash(&items[0].open_lines(100)).join("\n");
        assert!(expanded.contains("slack · Search Push, release"));
        assert!(expanded.contains("KnowledgeBase · Search knowledge December release"));
        assert!(!expanded.contains("filters"));
        assert!(failure.is_error);
        assert_eq!(write.name, "slack__slack_send_message");
        assert_eq!(unknown.name, "custom__search");
        assert!(assessment.summary.is_empty());
        assert!(
            squash(&items[4].lines(100))
                .join("\n")
                .contains("Assess answer")
        );

        let mut verbose = View::new();
        verbose.verbosity = Verbosity::Verbose;
        verbose.replay(&history);
        let verbose = verbose.take_committed();
        assert_eq!(verbose.len(), 6);
        assert!(verbose.iter().all(|item| matches!(item, Item::Tool(_))));
        assert!(
            squash(&verbose[0].lines(100))
                .join("\n")
                .contains("filters")
        );
    }

    #[test]
    fn reads_and_searches_group_until_something_else_comes() {
        let mut view = View::new();
        let turn = "t".to_owned();
        for (id, name, input) in [
            ("1", "grep", json!({"pattern": "fn main"})),
            ("2", "read", json!({"path": "src/main.rs"})),
        ] {
            view.apply(&Event::ActionStarted {
                turn: turn.clone(),
                call_id: id.into(),
                name: name.into(),
                input,
            });
            view.apply(&Event::ActionResult {
                turn: turn.clone(),
                call_id: id.into(),
                name: name.into(),
                outcome: Ok(crate::ui::tool_result("a\nb", false)),
                sent: crate::ui::tool_result("a\nb", false),
                duration_ms: 0,
            });
        }
        assert!(view.running_lines(60).is_empty());
        view.apply(&Event::ActionStarted {
            turn: turn.clone(),
            call_id: "3".into(),
            name: "apply_patch".into(),
            input: json!({"input": "*** Begin Patch\n*** Update File: src/main.rs\n-a\n+b\n+c\n*** End Patch"}),
        });
        view.apply(&Event::ActionResult {
            turn,
            call_id: "3".into(),
            name: "apply_patch".into(),
            outcome: Ok(crate::ui::tool_result("M src/main.rs", false)),
            sent: crate::ui::tool_result("M src/main.rs", false),
            duration_ms: 0,
        });
        let items = view.take_committed();
        assert!(matches!(&items[..], [Item::Explored(calls), Item::Tool(_)] if calls.len() == 2));
        assert_eq!(view.changes().get("src/main.rs"), Some(&(2, 1)));
    }

    #[test]
    fn exploration_counts_all_actions_and_opens_in_order() {
        let call = |name: &str, summary: &str| {
            Arc::new(ToolOutput {
                name: name.into(),
                summary: summary.into(),
                output: "result".into(),
                ..Default::default()
            })
        };
        let group = Item::Explored(vec![
            call("glob", "*.rs"),
            call("grep", "first"),
            call("read", "a.rs"),
            call("read", "b.rs"),
            call("read", "a.rs"),
            call("grep", "second"),
            call("read", "c.rs"),
            call("grep", "last"),
        ]);
        let rows = squash(&group.lines(80));
        assert_eq!(rows, ["", "◦ Explored 3 files, 1 find, 3 searches"]);
        let opened = squash(&group.open_lines(80));
        assert!(opened[2].contains("*.rs"));
        assert_eq!(opened.iter().filter(|r| *r == "result").count(), 8);
        assert!(group.lines(18).iter().all(|line| line.width() <= 18));
    }

    #[test]
    fn an_explored_block_keeps_the_order_merges_reads_and_quiets_misses() {
        let mut view = View::new();
        let turn = "t".to_owned();
        let missing =
            "file not found: AGENTS.md. Relative paths resolve against /w; use glob to find files.";
        for (id, name, input, output, is_error) in [
            ("1", "read", json!({"path": "AGENTS.md"}), missing, true),
            ("2", "read", json!({"path": "src/a.rs"}), "x\ny", false),
            ("3", "read", json!({"path": "src/a.rs"}), "x", false),
            (
                "4",
                "grep",
                json!({"pattern": "^    fn  main", "path": "src", "glob": "*.rs"}),
                "m",
                false,
            ),
            ("5", "read", json!({"path": "src/b.rs"}), "z", false),
        ] {
            view.apply(&Event::ActionStarted {
                turn: turn.clone(),
                call_id: id.into(),
                name: name.into(),
                input,
            });
            view.apply(&Event::ActionResult {
                turn: turn.clone(),
                call_id: id.into(),
                name: name.into(),
                outcome: Ok(crate::ui::tool_result(output, is_error)),
                sent: crate::ui::tool_result(output, is_error),
                duration_ms: 0,
            });
        }
        // A look still going is the block's last row.
        view.apply(&Event::ActionStarted {
            turn: turn.clone(),
            call_id: "6".into(),
            name: "glob".into(),
            input: json!({"pattern": "**/*.md", "path": "docs"}),
        });
        assert!(view.running_lines(100).is_empty());
        assert!(view.running_label().unwrap().contains("**/*.md"));
        assert!(
            squash(&view.take_committed()[0].lines(100))
                .iter()
                .any(|line| line.contains("file not found"))
        );
    }

    #[test]
    fn reasoning_uses_all_the_available_transcript_rows() {
        let mut view = View::new();
        let text = (1..=12)
            .map(|i| format!("thought {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.apply(&Event::ReasoningDelta {
            turn: "t".into(),
            text,
        });
        assert!(view.live_rows(80, 20).is_empty());
        view.verbosity = Verbosity::Verbose;
        assert_eq!(view.live_rows(80, 20).len(), 13);
        assert_eq!(
            squash(&view.live_rows(80, 3)),
            ["▎ thought 0s ⠋", "▎ thought 11", "▎ thought 12"]
        );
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
    fn normal_is_the_default_and_minimal_is_not_a_setting() {
        assert_eq!(Verbosity::default(), Verbosity::Normal);
        assert_eq!(Verbosity::parse("verbose"), Some(Verbosity::Verbose));
        assert_eq!(Verbosity::parse("minimal"), None);
        assert!(serde_json::from_value::<Verbosity>(json!("minimal")).is_err());
    }

    #[test]
    fn each_verbosity_shows_its_share_of_the_calls() {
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
        let output = "Process exited with code 0\nOutput:\nrunning 3 tests\ntest a ... ok\ntest b ... ok\n\
                      test c ... ok\ntest result: ok";
        let messages = [
            Message::user("run the tests"),
            Message::new(
                Role::Assistant,
                vec![Content::Thinking {
                    text: "Check the build".into(),
                    native: None,
                }],
            ),
            call(
                "c1",
                "exec_command",
                serde_json::json!({"cmd": "cargo test"}),
            ),
            result(
                "c1",
                "Process running with session ID 3\nOutput:\nstarting\n",
            ),
            Message::system_note(
                "Background command 3 (`cargo test`) exited with code 0. Call write_stdin with session_id 3 to read the rest of its output.",
            ),
            call("poll", "write_stdin", json!({"session_id":3})),
            result("poll", output),
            call("c2", "grep", serde_json::json!({"pattern": "fn main"})),
            result("c2", "src/main.rs:1:fn main() {}"),
            Message::assistant("All pass."),
        ];
        let shown = |verbosity| {
            let mut view = View::new();
            view.verbosity = verbosity;
            view.replay(&messages);
            view.take_committed()
                .iter()
                .flat_map(|item| squash(&item.lines(80)))
                .collect::<Vec<_>>()
        };
        // Normal: a block for each call; successful command output stays behind Enter.
        let normal = shown(Verbosity::Normal);
        assert!(!normal.iter().any(|l| l == "test result: ok"), "{normal:?}");
        assert!(normal.iter().any(|l| l == "◦ Ran cargo test"), "{normal:?}");
        assert!(!normal.iter().any(|l| l.contains("worked")), "{normal:?}");
        assert_eq!(
            normal.iter().filter(|l| l.contains("cargo test")).count(),
            1
        );
        assert!(
            !normal
                .iter()
                .any(|l| l.contains("wait for") || l.contains("Check the build"))
        );
        // Verbose: each call's output whole, the search's too.
        let full = shown(Verbosity::Verbose);
        assert!(full.iter().any(|l| l == "test a ... ok"), "{full:?}");
        assert!(full.iter().any(|l| l.contains("wait for 3")));
        assert!(full.iter().any(|l| l.contains("Check the build")));
        assert!(
            full.iter().any(|l| l.starts_with("search fn main")),
            "{full:?}"
        );
        assert!(
            full.iter().any(|l| l == "src/main.rs:1:fn main() {}"),
            "{full:?}"
        );
        assert!(full.iter().any(|l| l.contains("All pass.")), "{full:?}");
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
