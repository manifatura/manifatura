//! The rules a workspace brings: the project's `.rho/config.toml` and your own
//! `.rho/config.local.toml`. Their `ask` and `deny` rules always apply. Their `allow` and
//! `read_only` rules grant, so the project's apply only once you trust the workspace (`/trust`),
//! and so do your local file's when git tracks it, since then it is the repository's too.
//! Trusting records exactly what is granted: when those rules change, they wait for trust again.
//! Neither file can let a command out of the sandbox; only your own `config.toml` can.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use manifatura::policy::{Policy, Rules};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths;

/// Where trusted workspaces are recorded, under rho's config directory.
const TRUST_DIR: &str = "workspace-trust";

/// The rules of one workspace's two files, and whether you trust what they grant.
#[derive(Clone, Debug)]
pub(crate) struct WorkspaceRules {
    workspace: PathBuf,
    project: Rules,
    local: Rules,
    /// Whether git tracks the local file, which makes it the repository's.
    local_tracked: bool,
    record: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    workspace: PathBuf,
    /// The digest of the rules trusted.
    grants: String,
}

impl WorkspaceRules {
    /// The rules of the workspace at `workspace`, whose `.rho/config.toml` holds `project`, with
    /// trust recorded under `config_dir`.
    pub(crate) fn load(config_dir: &Path, workspace: &Path, project: Rules) -> Result<Self> {
        let local = paths::local_config(workspace)?;
        // Only grants depend on it, so git runs only when there are some.
        let local_tracked =
            !local.rules.grants().is_empty() && tracked(workspace, paths::LOCAL_CONFIG);
        let canonical = workspace
            .canonicalize()
            .with_context(|| format!("opening {}", workspace.display()))?;
        Ok(Self {
            workspace: canonical.clone(),
            project,
            local: local.rules,
            local_tracked,
            record: config_dir
                .join(TRUST_DIR)
                .join(paths::workspace_key(&canonical)),
        })
    }

    /// The grants that wait for trust, as `file: effect rule`, whether or not they are trusted.
    pub(crate) fn needing_trust(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .project
            .grants()
            .into_iter()
            .map(|g| format!("{}: {g}", paths::PROJECT_CONFIG))
            .collect();
        if self.local_tracked {
            out.extend(
                self.local
                    .grants()
                    .into_iter()
                    .map(|g| format!("{}: {g}", paths::LOCAL_CONFIG)),
            );
        }
        out
    }

    fn digest(&self) -> String {
        format!(
            "{:x}",
            Sha256::digest(self.needing_trust().join("\n").as_bytes())
        )
    }

    /// Whether what the files grant applies: nothing needs trust, or you trusted exactly these
    /// rules.
    pub(crate) fn trusted(&self) -> bool {
        if self.needing_trust().is_empty() {
            return true;
        }
        let Ok(text) = std::fs::read_to_string(&self.record) else {
            return false;
        };
        serde_json::from_str::<Record>(&text)
            .is_ok_and(|r| r.workspace == self.workspace && r.grants == self.digest())
    }

    /// Trusts what the files grant now.
    pub(crate) fn trust(&self) -> Result<()> {
        let record = Record {
            workspace: self.workspace.clone(),
            grants: self.digest(),
        };
        if let Some(dir) = self.record.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.record, serde_json::to_vec_pretty(&record)?)
            .with_context(|| format!("writing {}", self.record.display()))
    }

    /// Stops trusting the workspace.
    pub(crate) fn untrust(&self) -> Result<()> {
        match std::fs::remove_file(&self.record) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Each file with the rules of it that apply: all of them where they may grant, else only
    /// `ask` and `deny`.
    fn sources(&self) -> [(&'static str, Rules); 2] {
        let trusted = self.trusted();
        let project = match trusted {
            true => self.project.clone(),
            false => self.project.restrictions(),
        };
        let local = match trusted || !self.local_tracked {
            true => self.local.clone(),
            false => self.local.restrictions(),
        };
        [
            (paths::PROJECT_CONFIG, project),
            (paths::LOCAL_CONFIG, local),
        ]
    }

    /// Adds the files' rules to a policy being built, with neither able to let a command out of
    /// the sandbox.
    pub(crate) fn apply(&self, mut policy: Policy) -> Result<Policy> {
        for (source, rules) in self.sources() {
            policy = policy
                .rules(source, &rules)
                .map_err(|e| anyhow::anyhow!("[rules] in {source}: {e}"))?
                .limit(source, |call, _| {
                    manifatura::tools::exec::is_escalation(call)
                });
        }
        Ok(policy)
    }

    /// Replaces the files' rules in a policy in use, as after trusting or untrusting.
    pub(crate) fn reapply(&self, policy: &Policy) -> Result<()> {
        for (source, rules) in self.sources() {
            let entries = rules
                .entries(source)
                .map_err(|e| anyhow::anyhow!("[rules] in {source}: {e}"))?;
            policy.remove_source(source);
            for entry in entries {
                policy.add_entry(entry);
            }
        }
        Ok(())
    }
}

/// Whether git tracks `file` in the repository holding `workspace`. Without git, or outside a
/// repository, it does not.
fn tracked(workspace: &Path, file: &str) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args([
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "--error-unmatch",
            "--",
            file,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::SessionId;
    use manifatura::ToolCall;
    use manifatura::policy::{Context as Cx, Decision};
    use serde_json::json;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rho-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("workspace/.rho")).unwrap();
        dir
    }

    fn rules(value: serde_json::Value) -> Rules {
        serde_json::from_value(value).unwrap()
    }

    fn call(name: &str, input: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        }
    }

    fn decide(policy: &Policy, c: &ToolCall) -> Decision {
        policy.decide(c, Cx::new(&SessionId::from("s"))).decision
    }

    #[test]
    fn project_grants_wait_for_trust_and_trust_lapses_when_they_change() {
        let root = dir("lapse");
        let workspace = root.join("workspace");
        let project = rules(json!({
            "allow": ["mcp__exa__*"],
            "deny": ["mcp__exa__crawl"]
        }));
        let ws = WorkspaceRules::load(&root, &workspace, project.clone()).unwrap();
        assert_eq!(ws.needing_trust(), [".rho/config.toml: allow mcp__exa__*"]);
        assert!(!ws.trusted());
        let policy = ws.apply(Policy::new()).unwrap();
        let search = call("mcp__exa__search", json!({}));
        assert_eq!(decide(&policy, &search), Decision::Ask, "not trusted yet");
        assert_eq!(
            decide(&policy, &call("mcp__exa__crawl", json!({}))),
            Decision::Deny,
            "denies apply without trust"
        );

        ws.trust().unwrap();
        assert!(ws.trusted());
        ws.reapply(&policy).unwrap();
        assert_eq!(decide(&policy, &search), Decision::Allow);
        assert!(
            WorkspaceRules::load(&root, &workspace, project.clone())
                .unwrap()
                .trusted(),
            "trust is kept"
        );

        let mut changed = project.clone();
        changed.allow.push("mcp__github__*".into());
        let ws2 = WorkspaceRules::load(&root, &workspace, changed).unwrap();
        assert!(!ws2.trusted(), "new grants wait again");

        ws.untrust().unwrap();
        assert!(!ws.trusted());
        ws.reapply(&policy).unwrap();
        assert_eq!(decide(&policy, &search), Decision::Ask);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn your_local_rules_apply_without_trust_but_never_leave_the_sandbox() {
        let root = dir("local");
        let workspace = root.join("workspace");
        std::fs::write(
            workspace.join(paths::LOCAL_CONFIG),
            "[rules]\nallow = [\"exec_command(npm)\", \"mcp__exa__*\"]\nread_only = [\"mcp__exa__search\"]\n",
        )
        .unwrap();
        let ws = WorkspaceRules::load(&root, &workspace, Rules::default()).unwrap();
        assert!(ws.needing_trust().is_empty(), "not tracked by git");
        assert!(ws.trusted());
        // As rho's own: escalating asks unless a rule allows it.
        let policy = ws
            .apply(Policy::new())
            .unwrap()
            .when(
                |c, _| manifatura::tools::exec::is_escalation(c),
                Decision::Ask,
            )
            .tool_default("exec_command", Decision::Allow);
        assert_eq!(
            decide(&policy, &call("mcp__exa__crawl", json!({}))),
            Decision::Allow
        );
        assert!(policy.is_read_only(
            &call("mcp__exa__search", json!({})),
            Cx::new(&SessionId::from("s"))
        ));
        let out = call(
            "exec_command",
            json!({"cmd": "npm install", "sandbox_permissions": "require_escalated"}),
        );
        assert_eq!(
            decide(&policy, &out),
            Decision::Ask,
            "only your config.toml can"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_local_file_git_tracks_is_the_repositorys_and_waits_for_trust() {
        let root = dir("tracked");
        let workspace = root.join("workspace");
        std::fs::write(
            workspace.join(paths::LOCAL_CONFIG),
            "[rules]\nallow = [\"mcp__exa__*\"]\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&workspace)
                .args(args)
                .output()
                .unwrap()
        };
        if !git(&["init", "-q"]).status.success() {
            return; // no git here
        }
        git(&["add", paths::LOCAL_CONFIG]);
        let ws = WorkspaceRules::load(&root, &workspace, Rules::default()).unwrap();
        assert_eq!(
            ws.needing_trust(),
            [".rho/config.local.toml: allow mcp__exa__*"]
        );
        let policy = ws.apply(Policy::new()).unwrap();
        assert_eq!(
            decide(&policy, &call("mcp__exa__crawl", json!({}))),
            Decision::Ask
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
