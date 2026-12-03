//! User decisions for one opened folder. Each exact grant has its own atomic file,
//! so independent saves and revocations do not overwrite one another.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use manifatura::kit::{self, Answer, Approvals, Request};
use manifatura::policy::{Decision, Policy};
use manifatura::{Hooks, Tool, hook};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::Entry;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone)]
pub(crate) struct Grants {
    workspace: PathBuf,
    dir: PathBuf,
    // Fingerprint the configuration without writing endpoint credentials into grant files.
    servers: Arc<BTreeMap<String, Connection>>,
}

struct Connection {
    fingerprint: String,
    approve: bool,
}

#[derive(Serialize, Deserialize, Copy, Clone)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Allow,
    ReadOnly,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    server: String,
    connection: String,
    tool: String,
    kind: Kind,
}

impl Grant {
    fn id(&self) -> String {
        digest(&serde_json::to_vec(self).expect("grant is serializable"))
    }
}

impl Grants {
    pub(crate) fn new(
        config: &Path,
        workspace: &Path,
        servers: &[(String, Entry)],
    ) -> Result<Self> {
        let workspace = workspace.canonicalize()?;
        let dir = config
            .join("workspace-grants")
            .join(crate::paths::workspace_key(&workspace));
        let servers = servers
            .iter()
            .map(|(name, entry)| {
                let fingerprint = digest(&serde_json::to_vec(&entry.config)?);
                Ok((
                    name.clone(),
                    Connection {
                        fingerprint,
                        approve: entry.config.approve,
                    },
                ))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            workspace,
            dir,
            servers: Arc::new(servers),
        })
    }

    fn grant(&self, tool: &Tool, kind: Kind) -> Option<Grant> {
        let (server, tool) = tool.remote_origin()?;
        Some(Grant {
            server: server.into(),
            connection: self.servers.get(server)?.fingerprint.clone(),
            tool: tool.into(),
            kind,
        })
    }

    fn save(&self, grant: &Grant) -> Result<()> {
        let mut dirs = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dirs, 0o700);
        dirs.recursive(true).create(&self.dir)?;
        let temp = self.dir.join(format!(".{}", manifatura::new_id()));
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.create_new(true).write(true).open(&temp)?;
        let result = file
            .write_all(&serde_json::to_vec(grant)?)
            .and_then(|()| fs::rename(&temp, self.dir.join(grant.id())));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result?;
        Ok(())
    }

    fn saved(&self) -> Result<Vec<Grant>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut saved = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            saved.push(serde_json::from_slice(&fs::read(entry.path())?)?);
        }
        Ok(saved)
    }

    pub(crate) fn trusted_read(&self, tool: &Tool) -> bool {
        self.grant(tool, Kind::ReadOnly)
            .is_some_and(|g| self.dir.join(g.id()).is_file())
    }

    pub(crate) fn manage(&self, argument: &str, tools: &[Tool]) -> Result<String> {
        let help = "/mcp grants · /mcp revoke <grant-id> · /mcp trust-read <tool-name>";
        match argument.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["grants"] => {
                let mut lines = vec![format!(
                    "MCP grants for workspace {}",
                    self.workspace.display()
                )];
                let mut grants = Vec::new();
                for grant in self.saved()? {
                    let kind = match grant.kind {
                        Kind::Allow => "always allow",
                        Kind::ReadOnly => "trusted read-only",
                    };
                    grants.push(format!(
                        "{} → {} ({kind}): {}",
                        grant.server,
                        grant.tool,
                        &grant.id()[..12]
                    ));
                }
                grants.sort();
                lines.extend(grants);
                if lines.len() == 1 {
                    lines.push("No saved grants.".into());
                }
                lines.push(help.into());
                Ok(lines.join("\n"))
            }
            ["revoke", id]
                if (12..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                let mut matches = self
                    .saved()?
                    .into_iter()
                    .map(|grant| grant.id())
                    .filter(|full| full.starts_with(id));
                let full = matches.next().context("no such workspace grant")?;
                if matches.next().is_some() {
                    bail!("ambiguous grant ID; use the full ID");
                }
                fs::remove_file(self.dir.join(full)).context("revoking workspace grant")?;
                Ok(format!(
                    "Revoked {id} for workspace {}",
                    self.workspace.display()
                ))
            }
            ["trust-read", name] => {
                let mut matches = tools.iter().filter(|t| t.name() == *name);
                let grant = matches
                    .next()
                    .and_then(|t| self.grant(t, Kind::ReadOnly))
                    .context("select an exact connected MCP tool from /mcp")?;
                if matches.next().is_some() {
                    bail!("ambiguous tool name");
                }
                self.save(&grant)?;
                Ok(format!(
                    "Trusted {} → {} as read-only for workspace {}. Calls still follow approval rules.",
                    grant.server,
                    grant.tool,
                    self.workspace.display()
                ))
            }
            _ => bail!("{help}"),
        }
    }

    pub(crate) fn hooks(&self, policy: Policy, approvals: Approvals) -> Hooks {
        let grants = self.clone();
        Hooks::new().on(move |e: hook::ToolCall, cx| {
            let grants = grants.clone();
            let approvals = approvals.clone();
            let policy = policy.clone();
            async move {
                let Some(tool) = e.tool.as_ref().filter(|t| t.remote_origin().is_some()) else {
                    return hook::Decision::Run(e);
                };
                let Some(grant) = grants.grant(tool, Kind::Allow) else {
                    return hook::Decision::Deny("unknown MCP connection".into());
                };
                let selector = format!("mcp__{}__{}", grant.server, grant.tool);
                let verdict = policy.decide(
                    &e.call,
                    manifatura::policy::Context::new(cx.session_id())
                        .agent(cx.agent_name())
                        .alias(&selector),
                );
                let always_ask = grants.servers[&grant.server].approve;
                match verdict.decision {
                    Decision::Deny => {
                        return hook::Decision::Deny("the policy denies this MCP call".into());
                    }
                    Decision::Allow if !always_ask => return hook::Decision::Run(e),
                    _ => {}
                }
                let id = grant.id();
                let scope = format!("mcp:{}:{id}", grants.workspace.display());
                let key = kit::approval_key(&scope);
                let may_remember = !always_ask && verdict.rule.is_none();
                if cx.state::<bool>(&key) == Some(true)
                    || (may_remember && grants.dir.join(&id).is_file())
                {
                    return hook::Decision::Run(e);
                }
                let mut request = Request::new(cx.session_id().clone(), e.call.clone())
                    .scope(scope)
                    .reason(format!(
                        "{} → {} · workspace {} · a tool grant covers all arguments",
                        grant.server,
                        grant.tool,
                        grants.workspace.display()
                    ));
                if may_remember {
                    request = request.remember("this tool in this workspace");
                }
                let answer = approvals.ask(request, cx.abort()).await;
                kit::record(&cx, &e.call, &answer);
                match answer {
                    Answer::Deny(why) => return hook::Decision::Deny(kit::denial(why.as_deref())),
                    Answer::AllowAlways => cx.set_state(key, true),
                    Answer::AllowAndRemember if may_remember => {
                        if let Err(error) = grants.save(&grant) {
                            return hook::Decision::Deny(format!(
                                "could not save workspace approval: {error}"
                            ));
                        }
                    }
                    _ => {}
                }
                hook::Decision::Run(e)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::{Agent, Runtime, SessionId, testing::ScriptedProvider};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn lookup() -> Tool {
        Tool::new("jira__get_issue", "Look up an issue")
            .run_json(json!({"type":"object"}), |_, _| async { Ok("looked up") })
            .with_remote_origin("jira", "get.issue")
    }

    // Start a fresh session for each call. A previously saved grant must work for
    // both forms of dispatch and must not depend on the old session's approval state.
    async fn calls_prompted(grants: &Grants, deferred: bool, answer: Answer) -> usize {
        let tool = lookup().with_deferred(deferred);
        let provider = if deferred {
            ScriptedProvider::new().call(
                kit::CALL_TOOL,
                json!({"name":tool.name(),"input":{"issue":42}}),
            )
        } else {
            ScriptedProvider::new().call(tool.name(), json!({"issue":17}))
        }
        .text("done");
        let approvals = Approvals::new();
        let mut events = approvals.subscribe();
        let responses = approvals.clone();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let responder = tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                if let kit::ApprovalEvent::Requested(request) = event {
                    seen.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        request.remember.as_deref(),
                        Some("this tool in this workspace")
                    );
                    responses.answer(&request.id, answer.clone());
                }
            }
        });
        let agent = Agent::new("test")
            .tool(tool)
            .hooks(kit::catalog())
            .hooks(grants.hooks(Policy::new().default(Decision::Ask), approvals));
        let rt = Runtime::builder().provider(provider).build();
        let session = rt.session(&agent, SessionId::new());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            session
                .prompt("lookup")
                .await
                .unwrap()
                .wait()
                .await
                .unwrap();
        })
        .await
        .unwrap();
        responder.abort();
        count.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn workspace_approvals_are_exact_revocable_and_separate_from_read_only_trust() {
        let root = std::env::temp_dir().join(manifatura::new_id());
        let config = root.join("config");
        let folder = root.join("plain-folder");
        let nested = folder.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let open = |path: &Path, url| {
            Grants::new(
                &config,
                path,
                &[(
                    "jira".into(),
                    Entry {
                        config: manifatura::mcp::ServerConfig::http(url),
                        ..Entry::default()
                    },
                )],
            )
            .unwrap()
        };
        let grants = open(&folder, "https://one.example");
        assert_eq!(
            calls_prompted(&grants, false, Answer::AllowAndRemember).await,
            1
        );
        let reopened = open(&folder, "https://one.example");
        assert_eq!(calls_prompted(&reopened, true, Answer::Allow).await, 0);
        assert_eq!(
            calls_prompted(&open(&nested, "https://one.example"), true, Answer::Allow).await,
            1
        );
        assert_eq!(
            calls_prompted(&open(&folder, "https://two.example"), false, Answer::Allow).await,
            1
        );
        let tool = lookup();
        assert!(!reopened.trusted_read(&tool));
        let id = reopened.grant(&tool, Kind::Allow).unwrap().id();
        assert!(reopened.manage("grants", &[]).unwrap().contains(&id[..12]));
        reopened
            .manage(&format!("revoke {}", &id[..12]), &[])
            .unwrap();
        reopened
            .manage("trust-read jira__get_issue", std::slice::from_ref(&tool))
            .unwrap();
        assert!(reopened.trusted_read(&tool));
        assert!(!reopened.trusted_read(&tool.with_remote_origin("jira", "get_issue")));
        assert_eq!(calls_prompted(&reopened, true, Answer::Allow).await, 1);
        fs::remove_dir_all(root).unwrap();
    }
}
