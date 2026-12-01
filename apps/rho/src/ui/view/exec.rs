//! Parses command reports for transcript previews and background command updates.

use super::{TAIL_LINES, Verbosity};

/// A command's output lines that are not blank, as the terminal last left each.
fn exec_lines(report: &str) -> Vec<String> {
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

/// A command's output size, exit code, or background task ID, and whether it failed.
pub(super) fn exec_facts(report: &str, verbosity: Verbosity) -> (String, bool) {
    if verbosity == Verbosity::Normal
        && let Some(code) = exec_exit(report)
    {
        return if code == 0 {
            (String::new(), false)
        } else {
            (format!("exit {code}"), true)
        };
    }
    let size = match exec_lines(report).len() {
        0 => "no output".to_owned(),
        1 => "1 line".to_owned(),
        n => format!("{n} lines"),
    };
    for line in exec_header(report).lines() {
        if let Some(code) = line.strip_prefix("Process exited with code ") {
            return match code.trim() {
                "0" => (size, false),
                code => (format!("exit {code} · {size}"), true),
            };
        }
        if let Some(id) = line.strip_prefix("Process running with session ID ") {
            return (format!("task {} · background", id.trim()), false);
        }
    }
    (size, false)
}
