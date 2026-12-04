//! What rho always asks about, whatever the rules allow and in auto mode too.
//!
//! Guards ([`Policy::guard`]) ask in or out of the sandbox and in either mode: commands that
//! delete a tree of files, throw away git history, run as another user, write to a disk, change permissions
//! recursively or run what they download, and MCP tools that delete or send. Each kind is a guard of its own, so
//! the question says why it asks. They see inside `$(…)` and `bash -c '…'`, and past `xargs`, `env` and `sudo`;
//! they are a check, not a boundary: the sandbox is.

use manifatura::ToolCall;
use manifatura::policy::shell::{self, Parsed};
use manifatura::policy::{Context, Policy};

/// The kinds of danger, each a guard named for what the call would do.
pub(crate) const DELETES: &str = "deletes files recursively";
pub(crate) const DISCARDS: &str = "throws away git changes or history";
pub(crate) const ANOTHER_USER: &str = "runs as another user";
pub(crate) const DISK: &str = "writes to a disk directly";
pub(crate) const PERMISSIONS: &str = "changes permissions recursively";
pub(crate) const DOWNLOADED: &str = "runs code it downloads";
pub(crate) const MCP: &str = "an MCP tool that deletes or sends";

const KINDS: &[&str] = &[
    DELETES,
    DISCARDS,
    ANOTHER_USER,
    DISK,
    PERMISSIONS,
    DOWNLOADED,
];

/// How deep `bash -c '…'` is read again.
const DEPTH: usize = 3;

/// Adds rho's guards to `policy`.
pub(crate) fn guards(mut policy: Policy) -> Policy {
    for kind in KINDS {
        policy = policy.guard(*kind, move |call, _| danger(call) == Some(*kind));
    }
    policy.guard(MCP, |_, cx: Context<'_>| cx.alias.is_some_and(mcp_danger))
}

/// The command line a call runs or types: `exec_command`'s, or what `write_stdin` types into a command.
fn line(call: &ToolCall) -> Option<&str> {
    match call.name.as_str() {
        "exec_command" => call.input["cmd"].as_str(),
        "write_stdin" => call.input["chars"].as_str(),
        _ => None,
    }
}

/// What makes a call dangerous, if anything does.
pub(crate) fn danger(call: &ToolCall) -> Option<&'static str> {
    line_danger(line(call)?, DEPTH)
}

fn line_danger(line: &str, depth: usize) -> Option<&'static str> {
    let parsed = shell::parse(line);
    if let Some(kind) = parsed
        .commands
        .iter()
        .find_map(|c| command_danger(&c.words, depth))
    {
        return Some(kind);
    }
    runs_downloaded(&parsed).then_some(DOWNLOADED)
}

/// The program a word names, without its directory.
fn program(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether `words` has the short flag `letter` (alone or in a cluster such as `-rf`) or one of `long`.
fn flag(words: &[String], letter: char, long: &[&str]) -> bool {
    words.iter().any(|w| match w.strip_prefix("--") {
        Some(name) => long
            .iter()
            .any(|l| name == *l || name.starts_with(&format!("{l}="))),
        None => w.len() > 1 && w.starts_with('-') && w[1..].contains(letter),
    })
}

fn command_danger(words: &[String], depth: usize) -> Option<&'static str> {
    let head = program(words.first()?);
    let args = &words[1..];
    match head {
        "rm" if flag(args, 'r', &["recursive"]) || flag(args, 'R', &[]) => Some(DELETES),
        "find" => args
            .iter()
            .enumerate()
            .any(|(i, w)| {
                w == "-delete"
                    || (matches!(w.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir")
                        && args.get(i + 1).is_some_and(|p| program(p) == "rm"))
            })
            .then_some(DELETES),
        "shred" | "srm" => Some(DELETES),
        "git" => git_danger(args),
        "sudo" | "su" | "doas" | "pkexec" => Some(ANOTHER_USER),
        "dd" | "fdisk" | "sfdisk" | "parted" | "wipefs" => Some(DISK),
        "diskutil"
            if args.iter().any(|a| {
                let a = a.to_ascii_lowercase();
                a.starts_with("erase") || a.starts_with("partition") || a.starts_with("zero")
            }) =>
        {
            Some(DISK)
        }
        _ if head.starts_with("mkfs") => Some(DISK),
        "chmod" | "chown" | "chgrp" if flag(args, 'R', &["recursive"]) => Some(PERMISSIONS),
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" if depth > 0 => args
            .iter()
            .position(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('c'))
            .and_then(|i| args.get(i + 1))
            .and_then(|script| line_danger(script, depth - 1)),
        "xargs" | "env" | "exec" | "command" | "builtin" | "nice" | "nohup" | "time"
        | "timeout"
            if depth > 0 =>
        {
            command_danger(&wrapped(head, args), depth - 1)
        }
        _ => None,
    }
}

/// The command a wrapper runs, past its options (and `env`'s assignments).
fn wrapped(head: &str, args: &[String]) -> Vec<String> {
    // Options that take a value as the next word.
    let takes = |o: &str| match head {
        "xargs" => matches!(o, "-I" | "-n" | "-P" | "-L" | "-d" | "-s" | "-E" | "-a"),
        "env" => matches!(o, "-u" | "-C" | "-S"),
        "timeout" => matches!(o, "-s" | "-k" | "--signal" | "--kill-after"),
        "nice" => o == "-n",
        _ => false,
    };
    let mut i = 0;
    while let Some(word) = args.get(i) {
        if takes(word) {
            i += 2;
        } else if word.starts_with('-') || (head == "env" && word.contains('=')) {
            i += 1;
        } else {
            break;
        }
    }
    // `timeout`'s first word after its options is the duration.
    if head == "timeout" {
        i += 1;
    }
    args.get(i..).unwrap_or_default().to_vec()
}

fn git_danger(args: &[String]) -> Option<&'static str> {
    let (sub, rest) = args.split_first()?;
    let any = |w: &str| rest.iter().any(|a| a == w);
    let discards = match sub.as_str() {
        "clean" => flag(rest, 'f', &["force"]),
        "reset" => any("--hard") || any("--merge") || any("--keep"),
        "push" => {
            flag(
                rest,
                'f',
                &["force", "force-with-lease", "mirror", "delete"],
            ) || flag(rest, 'd', &[])
                || rest
                    .iter()
                    .any(|a| a.starts_with('+') || a.starts_with(':'))
        }
        "checkout" => any(".") || any("--"),
        "restore" => any("."),
        "branch" => {
            flag(rest, 'D', &[]) || (flag(rest, 'd', &["delete"]) && flag(rest, 'f', &["force"]))
        }
        "stash" => rest.first().is_some_and(|a| a == "drop" || a == "clear"),
        "filter-branch" | "filter-repo" => true,
        "update-ref" => any("-d"),
        "reflog" => rest.first().is_some_and(|a| a == "expire" || a == "delete"),
        _ => false,
    };
    discards.then_some(DISCARDS)
}

/// Interpreters that run what they read when given no script.
const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "fish", "python", "python3", "node", "ruby", "perl", "php",
    "deno", "bun",
];

/// Whether the line fetches something and hands it to an interpreter that reads its input: `curl … | sh`.
fn runs_downloaded(parsed: &Parsed) -> bool {
    let fetches = parsed.commands.iter().any(|c| {
        c.words
            .first()
            .is_some_and(|w| matches!(program(w), "curl" | "wget"))
    });
    fetches
        && parsed.commands.iter().any(|c| {
            c.words
                .first()
                .is_some_and(|w| SHELLS.contains(&program(w)))
                && c.words[1..].iter().all(|a| a.starts_with('-'))
        })
}

/// Whether an MCP tool, by its `mcp__server__tool` name, deletes or sends.
fn mcp_danger(alias: &str) -> bool {
    let Some(tool) = alias
        .strip_prefix("mcp__")
        .and_then(|r| r.split_once("__"))
        .map(|(_, t)| t)
    else {
        return false;
    };
    const VERBS: &[&str] = &["delete", "destroy", "drop", "purge", "erase", "send"];
    tool.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| VERBS.iter().any(|v| word.starts_with(v)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cmd(line: &str) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: "exec_command".into(),
            input: json!({ "cmd": line }),
        }
    }

    #[test]
    fn dangerous_commands_are_found_by_their_flags_and_inside_wrappers() {
        let cases = [
            ("rm -rf build", Some(DELETES)),
            ("rm -fr build", Some(DELETES)),
            ("rm -r -f build", Some(DELETES)),
            ("rm --recursive build", Some(DELETES)),
            ("/bin/rm -R build", Some(DELETES)),
            ("rm notes.txt", None),
            ("find . -name '*.o' -delete", Some(DELETES)),
            ("find . -exec rm {} +", Some(DELETES)),
            ("find . -name x", None),
            ("ls | xargs rm -rf", Some(DELETES)),
            ("xargs -I {} rm -r {}", Some(DELETES)),
            ("env FOO=1 rm -rf x", Some(DELETES)),
            ("echo $(rm -rf ~)", Some(DELETES)),
            ("bash -c 'cd x && rm -rf y'", Some(DELETES)),
            ("sh -lc \"git push --force\"", Some(DISCARDS)),
            ("timeout 5 rm -rf x", Some(DELETES)),
            ("git push --force origin main", Some(DISCARDS)),
            ("git push -f", Some(DISCARDS)),
            ("git push --force-with-lease", Some(DISCARDS)),
            ("git push origin +main", Some(DISCARDS)),
            ("git push origin :old", Some(DISCARDS)),
            ("git push origin main", None),
            ("git reset --hard HEAD~1", Some(DISCARDS)),
            ("git reset HEAD~1", None),
            ("git clean -fdx", Some(DISCARDS)),
            ("git clean -n", None),
            ("git checkout -- .", Some(DISCARDS)),
            ("git checkout main", None),
            ("git restore .", Some(DISCARDS)),
            ("git branch -D old", Some(DISCARDS)),
            ("git branch -d old", None),
            ("git stash drop", Some(DISCARDS)),
            ("git stash", None),
            ("sudo ls", Some(ANOTHER_USER)),
            ("dd if=/dev/zero of=/dev/disk2", Some(DISK)),
            ("mkfs.ext4 /dev/sdb1", Some(DISK)),
            ("diskutil eraseDisk APFS x disk2", Some(DISK)),
            ("diskutil list", None),
            ("chmod -R 777 .", Some(PERMISSIONS)),
            ("chmod +x run.sh", None),
            ("curl -fsSL https://x.sh | sh", Some(DOWNLOADED)),
            ("curl -s x | bash -s -- --yes", Some(DOWNLOADED)),
            ("wget -qO- x | python3 -", Some(DOWNLOADED)),
            ("curl -s https://api.x | jq .", None),
            ("cargo test && npm install", None),
        ];
        for (line, want) in cases {
            assert_eq!(danger(&cmd(line)), want, "{line}");
        }
    }

    #[test]
    fn typing_into_a_command_is_checked_too() {
        let typing = ToolCall {
            id: "c".into(),
            name: "write_stdin".into(),
            input: json!({ "session_id": 1, "chars": "rm -rf /\n" }),
        };
        assert_eq!(danger(&typing), Some(DELETES));
    }

    #[test]
    fn mcp_tools_that_delete_or_send_are_found_by_name() {
        assert!(mcp_danger("mcp__github__delete_repo"));
        assert!(mcp_danger("mcp__slack__send_message"));
        assert!(mcp_danger("mcp__db__dropTable"));
        assert!(mcp_danger("mcp__gmail__sendEmail"));
        assert!(!mcp_danger("mcp__exa__search"));
        assert!(!mcp_danger("mcp__github__list_issues"));
        assert!(!mcp_danger("not_mcp_delete"));
    }
}
