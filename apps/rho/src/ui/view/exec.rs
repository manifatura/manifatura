//! Parses command reports for transcript previews and background command updates.

use super::TAIL_LINES;

/// A command's output lines that are not blank, as the terminal last left each.
pub(super) fn exec_lines(report: &str) -> Vec<String> {
    report
        .split_once("Output:\n")
        .map_or("", |(_, o)| o)
        .lines()
        .map(|l| strip_ansi_escapes::strip_str(l.rsplit('\r').next().unwrap_or_default()))
        .map(|l| l.trim_end().replace('\t', "    "))
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// The last lines of a command's output, shown under it.
pub(super) fn exec_tail(report: &str) -> Vec<String> {
    let mut lines = exec_lines(report);
    lines.split_off(lines.len().saturating_sub(TAIL_LINES))
}

/// The report before the command's output.
fn exec_header(report: &str) -> &str {
    report
        .split_once("Output:\n")
        .map_or(report, |(header, _)| header)
}

pub(super) fn exec_session(report: &str) -> Option<u32> {
    exec_header(report).lines().find_map(|line| {
        line.strip_prefix("Process running with session ID ")?
            .trim()
            .parse()
            .ok()
    })
}

pub(super) fn exec_exit(report: &str) -> Option<i32> {
    exec_header(report).lines().find_map(|line| {
        line.strip_prefix("Process exited with code ")?
            .trim()
            .parse()
            .ok()
    })
}

/// How a command ended when that was not well, or the background task it is; and whether it failed.
pub(super) fn exec_facts(report: &str) -> (String, bool) {
    match (exec_exit(report), exec_session(report)) {
        (Some(0), _) => (String::new(), false),
        (Some(code), _) => (format!("exit {code}"), true),
        (None, Some(id)) => (format!("task {id} · background"), false),
        (None, None) => (String::new(), false),
    }
}
