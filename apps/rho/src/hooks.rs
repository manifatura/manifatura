//! Your hooks, from `[hooks]` in your own `config.toml`: programs rho runs on an event, in the Agent Plugins
//! portable hooks contract (`manifatura::kit::command`), so a hook written for Codex or Copilot runs unchanged.
//!
//! ```toml
//! [[hooks.PreToolUse]]
//! match = "exec_command(git push)"   # a rule, as under [rules]; every call when left out
//! command = ["~/bin/check-push"]
//! timeout = "10s"                     # required: "500ms", "10s", "5m"
//! output = "64KiB"                    # required: bytes it may print, "16KiB", "1MiB" or a number
//! on_failure = "block"                # required: "ignore", or "block" (UserPromptSubmit, PreToolUse)
//! sandbox = "workspace"               # as [mcp.*]: "workspace" (default), "read-only" or "off"
//! network = false                     # default true
//! writable = ["~/.cache"]             # where else it may write; default ~/.npm and ~/.cache
//! pass_env = ["GITHUB_TOKEN"]         # your variables it may see
//! ```
//!
//! The events are `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse` and `Stop`. A hook runs in
//! rho's sandbox, like an MCP server, unless this file says `sandbox = "off"`. Hooks come only from your
//! `config.toml`: a workspace's `.rho/config.toml` or `.rho/config.local.toml` can't add one, so a repository
//! you clone can't make rho run a program.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use manifatura::actions::Action;
use manifatura::kit::command::{CommandHook, CommandHooks, HookEnv, HookPoint, Limits, OnFailure};
use manifatura::policy::{Context, Effect, Policy, Resources, Rule};
use manifatura::tools::fetch::FETCH_TOOL;
use manifatura::{Env, SessionId};
use serde::Deserialize;

use crate::mcp::{Confine, Jail};

/// `[hooks]` in your `config.toml`, by event.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HooksConfig {
    #[serde(rename = "SessionStart", default)]
    session_start: Vec<HookEntry>,
    #[serde(rename = "UserPromptSubmit", default)]
    user_prompt_submit: Vec<HookEntry>,
    #[serde(rename = "PreToolUse", default)]
    pre_tool_use: Vec<HookEntry>,
    #[serde(rename = "PostToolUse", default)]
    post_tool_use: Vec<HookEntry>,
    #[serde(rename = "Stop", default)]
    stop: Vec<HookEntry>,
}

/// One hook.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HookEntry {
    #[serde(rename = "match")]
    matcher: Option<String>,
    command: Vec<String>,
    timeout: String,
    output: String,
    on_failure: Failure,
    sandbox: Option<Confine>,
    network: Option<bool>,
    writable: Option<Vec<String>>,
    pass_env: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Failure {
    Ignore,
    Block,
}

/// A hook as `/hooks` shows it.
#[derive(Clone, Debug)]
pub(crate) struct Listed {
    pub(crate) event: &'static str,
    pub(crate) matcher: Option<String>,
    pub(crate) command: String,
    pub(crate) runs: &'static str,
    pub(crate) digest: String,
}

/// A workspace config's `[hooks]`, which rho refuses.
#[derive(Debug)]
pub(crate) struct NotHere;

impl<'de> Deserialize<'de> for NotHere {
    fn deserialize<D: serde::Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom(
            "hooks are read only from your own config.toml, never from a workspace",
        ))
    }
}

impl HooksConfig {
    fn entries(&self) -> Vec<(HookPoint, &HookEntry)> {
        [
            (HookPoint::SessionStart, &self.session_start),
            (HookPoint::UserPromptSubmit, &self.user_prompt_submit),
            (HookPoint::PreToolUse, &self.pre_tool_use),
            (HookPoint::PostToolUse, &self.post_tool_use),
            (HookPoint::Stop, &self.stop),
        ]
        .into_iter()
        .flat_map(|(point, list)| list.iter().map(move |e| (point, e)))
        .collect()
    }

    /// The hooks, each sandbox's under one bundle, and what `/hooks` lists; nothing when there are none.
    pub(crate) fn build(&self, cwd: &Path) -> Result<(Vec<CommandHooks>, Vec<Listed>)> {
        let mut groups: Vec<(Jail, Vec<CommandHook>)> = Vec::new();
        let mut listed = Vec::new();
        for (point, entry) in self.entries() {
            let at = || format!("[[hooks.{}]] {:?}", point.name(), entry.command);
            let (hook, jail) = entry.hook(point).with_context(at)?;
            listed.push(Listed {
                event: point.name(),
                matcher: entry.matcher.clone(),
                command: hook.argv.join(" "),
                runs: jail.describe(),
                digest: hook.digest(),
            });
            match groups.iter_mut().find(|(j, _)| *j == jail) {
                Some((_, hooks)) => hooks.push(hook),
                None => groups.push((jail, vec![hook])),
            }
        }
        let mut bundles = Vec::new();
        for (jail, hooks) in groups {
            let env: Arc<dyn Env> = if jail.sandbox == Confine::Off {
                Arc::new(manifatura::tools::Local::new(cwd)?)
            } else {
                Arc::from(jail.env()?)
            };
            bundles.push(CommandHooks::new(hooks, HookEnv::Given(env), profile)?);
        }
        Ok((bundles, listed))
    }
}

impl HookEntry {
    fn hook(&self, point: HookPoint) -> Result<(CommandHook, Jail)> {
        let Some((program, args)) = self.command.split_first() else {
            bail!("command is empty");
        };
        let program = crate::paths::expand_home(program).display().to_string();
        let limits = Limits::new(duration(&self.timeout)?, size(&self.output)?);
        let on_failure = match self.on_failure {
            Failure::Ignore => OnFailure::Ignore,
            Failure::Block => OnFailure::Block,
        };
        let mut hook = CommandHook::new(
            point,
            std::iter::once(program).chain(args.iter().cloned()),
            limits,
            on_failure,
        );
        if let Some(text) = &self.matcher {
            hook = hook.matching(matcher(text)?);
        }
        let defaults = Jail::default();
        let jail = Jail {
            sandbox: self.sandbox.unwrap_or(defaults.sandbox),
            network: self.network.unwrap_or(defaults.network),
            writable: self.writable.clone().unwrap_or(defaults.writable),
            pass_env: self.pass_env.clone().unwrap_or(defaults.pass_env),
        };
        Ok((hook, jail))
    }
}

/// Whether a call is one `rule` names, read as `[rules]` reads it.
fn matcher(text: &str) -> Result<impl Fn(&Action) -> bool + Send + Sync + 'static> {
    let rule = Rule::parse(text).map_err(|e| anyhow::anyhow!("match: {e}"))?;
    let policy = Policy::new()
        .resources(FETCH_TOOL, Resources::host("url"))
        .rule(rule, Effect::Deny)
        .default(Effect::Allow);
    let session = SessionId::from("hooks");
    Ok(move |action: &Action| policy.decide(action, Context::new(&session)).rule.is_some())
}

/// A call's `tool_profile`, from rho's tools.
fn profile(action: &Action) -> Option<String> {
    let profile = match action.name.as_str() {
        "exec_command" | "write_stdin" => "shell",
        "read" | "grep" | "glob" => "file.read",
        "apply_patch" => "file.modify",
        FETCH_TOOL => "web.fetch",
        _ if action
            .alias
            .as_deref()
            .is_some_and(|a| a.starts_with("mcp__")) =>
        {
            "mcp"
        }
        _ => return None,
    };
    Some(profile.to_owned())
}

/// `500ms`, `10s`, `5m`.
fn duration(text: &str) -> Result<Duration> {
    let text = text.trim();
    let (number, unit) = text.split_at(
        text.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(text.len()),
    );
    let n: u64 = number
        .parse()
        .with_context(|| format!("timeout `{text}`: write it as 500ms, 10s or 5m"))?;
    Ok(match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n * 60),
        _ => bail!("timeout `{text}`: write it as 500ms, 10s or 5m"),
    })
}

/// `65536`, `64KiB`, `1MiB`.
fn size(text: &str) -> Result<usize> {
    let text = text.trim();
    let (number, unit) = text.split_at(
        text.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(text.len()),
    );
    let n: usize = number
        .parse()
        .with_context(|| format!("output `{text}`: write it as 65536, 64KiB or 1MiB"))?;
    Ok(match unit {
        "" => n,
        "KiB" => n * 1024,
        "MiB" => n * 1024 * 1024,
        _ => bail!("output `{text}`: write it as 65536, 64KiB or 1MiB"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(text: &str) -> Result<HooksConfig> {
        #[derive(Deserialize)]
        struct File {
            hooks: HooksConfig,
        }
        Ok(toml::from_str::<File>(text)?.hooks)
    }

    #[test]
    fn a_hook_needs_its_limits() {
        for missing in ["timeout", "output", "on_failure"] {
            let mut lines = vec![
                "[[hooks.Stop]]",
                "command = [\"/bin/true\"]",
                "timeout = \"1s\"",
                "output = \"1KiB\"",
                "on_failure = \"ignore\"",
            ];
            lines.retain(|l| !l.starts_with(missing));
            let error = config(&lines.join("\n")).unwrap_err().to_string();
            assert!(error.contains(missing), "{missing}: {error}");
        }
    }

    #[test]
    fn hooks_build_with_their_limits_and_matchers() {
        let c = config(
            r#"
            [[hooks.PreToolUse]]
            match = "exec_command(git push)"
            command = ["/bin/true"]
            timeout = "10s"
            output = "64KiB"
            on_failure = "block"
            network = false

            [[hooks.Stop]]
            command = ["/bin/true", "--quiet"]
            timeout = "5m"
            output = "16384"
            on_failure = "ignore"
            sandbox = "off"
            "#,
        )
        .unwrap();
        let (bundles, listed) = c.build(&std::env::temp_dir()).unwrap();
        assert_eq!(bundles.len(), 2, "one bundle per sandbox");
        let pre = &bundles[0].commands()[0];
        assert_eq!(pre.limits, Limits::new(Duration::from_secs(10), 64 * 1024));
        assert_eq!(pre.on_failure, OnFailure::Block);
        assert_eq!(listed[0].runs, "sandboxed, no network");
        assert_eq!(listed[1].runs, "unsandboxed");
        assert_eq!(listed[1].command, "/bin/true --quiet");
    }

    #[test]
    fn block_where_nothing_can_be_refused_is_an_error() {
        let c = config(
            "[[hooks.Stop]]\ncommand = [\"/bin/true\"]\ntimeout = \"1s\"\noutput = \"1KiB\"\non_failure = \"block\"",
        )
        .unwrap();
        assert!(c.build(&std::env::temp_dir()).is_err());
    }

    #[test]
    fn a_match_reads_as_a_rule() {
        let m = matcher("exec_command(git push)").unwrap();
        let call = |cmd: &str| Action::new("exec_command", json!({ "cmd": cmd }));
        assert!(m(&call("git push origin main")));
        assert!(m(&call("cargo test && git push")));
        assert!(!m(&call("git status")));
        assert!(!m(&Action::new("read", json!({ "path": "a" }))));
    }

    #[test]
    fn limits_read_as_written() {
        assert_eq!(duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(duration("5m").unwrap(), Duration::from_secs(300));
        assert!(duration("5").is_err());
        assert_eq!(size("64KiB").unwrap(), 65536);
        assert_eq!(size("2MiB").unwrap(), 2 * 1024 * 1024);
        assert!(size("1GB").is_err());
    }

    #[test]
    fn a_workspace_config_cant_have_hooks() {
        let error = toml::from_str::<crate::paths::ProjectConfig>(
            "[[hooks.Stop]]\ncommand = [\"/bin/true\"]",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("only from your own config.toml"), "{error}");
    }
}
