//! Edits MCP server entries and user-owned workspace overrides.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use toml_edit::{Array, DocumentMut, Item, Table};

use super::edit;

/// Each disabled item has its own empty file so independent changes don't overwrite one another.
pub(crate) struct WorkspaceOverrides(PathBuf);

impl WorkspaceOverrides {
    fn open(config: &Path, workspace: &Path, directory: &str) -> Result<Self> {
        let canonical = workspace
            .canonicalize()
            .with_context(|| format!("resolving workspace {}", workspace.display()))?;
        Ok(Self(
            config
                .join(directory)
                .join(super::workspace_key(&canonical)),
        ))
    }

    pub(crate) fn new(config: &Path, workspace: &Path) -> Result<Self> {
        Self::open(config, workspace, "workspace-mcp")
    }

    pub(crate) fn skills(config: &Path, workspace: &Path) -> Result<Self> {
        Self::open(config, workspace, "workspace-skills")
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.0
            .join(format!("{:x}", Sha256::digest(name.as_bytes())))
    }

    pub(crate) fn disabled(&self, name: &str) -> Result<bool> {
        self.marker(name)
            .try_exists()
            .with_context(|| format!("reading workspace setting for {name}"))
    }

    pub(crate) fn apply(&self, name: &str, entry: &mut crate::mcp::Entry) -> Result<()> {
        entry.availability.workspace_disabled = self.disabled(name)?;
        Ok(())
    }

    pub(crate) fn set_disabled(&self, name: &str, disabled: bool) -> Result<()> {
        let result = if disabled {
            fs::create_dir_all(&self.0)
                .with_context(|| format!("creating {}", self.0.display()))?;
            match fs::File::create_new(self.marker(name)) {
                Ok(_) => Ok(()),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
                Err(error) => Err(error),
            }
        } else {
            fs::remove_file(self.marker(name)).or_else(|error| match error.kind() {
                ErrorKind::NotFound => Ok(()),
                _ => Err(error),
            })
        };
        result.with_context(|| format!("saving workspace setting for {name}"))
    }
}

/// An MCP server as `rho mcp add` writes it under `[mcp.<name>]`.
#[derive(Debug, Default)]
pub(crate) struct NewServer {
    pub(crate) url: Option<String>,
    pub(crate) redirect_path: Option<String>,
    pub(crate) command: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) env_headers: BTreeMap<String, String>,
    pub(crate) eager: bool,
}

/// The `[mcp]` table, made when there is none.
fn mcp_table(doc: &mut DocumentMut) -> Result<&mut Table> {
    let item = doc.entry("mcp").or_insert_with(|| {
        let mut table = Table::new();
        table.set_implicit(true);
        table.set_position(Some(isize::MAX));
        Item::Table(table)
    });
    item.as_table_mut().context("`mcp` is not a table")
}

fn inline(map: &BTreeMap<String, String>) -> toml_edit::Value {
    let mut table = toml_edit::InlineTable::new();
    for (k, v) in map {
        table.insert(k, v.as_str().into());
    }
    toml_edit::Value::InlineTable(table)
}

/// Writes `server` as `[mcp.<name>]` in `path`, replacing one of that name when `replace`; `false` when there is
/// one and it was kept. The rest of the file stays as it is.
pub(crate) fn add_mcp(path: &Path, name: &str, server: &NewServer, replace: bool) -> Result<bool> {
    edit(path, |doc| {
        let mcp = mcp_table(doc)?;
        if mcp.contains_key(name) && !replace {
            return Ok(false);
        }
        let mut table = Table::new();
        if let Some(url) = &server.url {
            table.insert("url", toml_edit::value(url.as_str()));
        }
        if let Some(path) = &server.redirect_path {
            let mut oauth = Table::new();
            oauth.insert("redirect_path", toml_edit::value(path.as_str()));
            table.insert("oauth", Item::Table(oauth));
        }
        if let Some((command, args)) = server.command.split_first() {
            table.insert("command", toml_edit::value(command.as_str()));
            if !args.is_empty() {
                let args: Array = args.iter().map(String::as_str).collect();
                table.insert("args", toml_edit::value(args));
            }
        }
        for (key, map) in [
            ("env", &server.env),
            ("headers", &server.headers),
            ("env_headers", &server.env_headers),
        ] {
            if !map.is_empty() {
                table.insert(key, toml_edit::value(inline(map)));
            }
        }
        if server.eager {
            table.insert("eager", toml_edit::value(true));
        }
        mcp.insert(name, Item::Table(table));
        Ok(true)
    })
}

/// Takes `[mcp.<name>]` out of `path`; `false` when there was none.
pub(crate) fn remove_mcp(path: &Path, name: &str) -> Result<bool> {
    edit(path, |doc| {
        let Some(mcp) = doc.get_mut("mcp").and_then(Item::as_table_mut) else {
            return Ok(false);
        };
        Ok(mcp.remove(name).is_some())
    })
}

/// Sets whether `[mcp.<name>]` in `path` is disabled; `false` when there is no such server.
pub(crate) fn set_mcp_disabled(path: &Path, name: &str, disabled: bool) -> Result<bool> {
    edit(path, |doc| {
        let Some(server) = doc
            .get_mut("mcp")
            .and_then(|mcp| mcp.get_mut(name))
            .and_then(Item::as_table_like_mut)
        else {
            return Ok(false);
        };
        if disabled {
            server.insert("disabled", toml_edit::value(true));
        } else {
            server.remove("disabled");
        }
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{self, Entry, Status};

    #[test]
    fn skill_overrides_are_personal_and_workspace_local() {
        let root = std::env::temp_dir().join(manifatura::new_id());
        let a = root.join("a");
        let b = root.join("b");
        let config = root.join("config");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let settings = WorkspaceOverrides::skills(&config, &a).unwrap();
        settings.set_disabled("release", true).unwrap();
        let reopened = WorkspaceOverrides::skills(&config, &a.join(".")).unwrap();
        assert!(reopened.disabled("release").unwrap());
        assert!(
            !WorkspaceOverrides::skills(&config, &b)
                .unwrap()
                .disabled("release")
                .unwrap()
        );
        assert!(
            !WorkspaceOverrides::new(&config, &a)
                .unwrap()
                .disabled("release")
                .unwrap()
        );
        assert!(!a.join(super::super::PROJECT_CONFIG).exists());
        reopened.set_disabled("release", false).unwrap();
        assert!(!settings.disabled("release").unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn workspace_mcp_overrides_persist_and_skip_connections() {
        let root = std::env::temp_dir().join(format!(
            "rho-mcp-overrides-{}",
            manifatura::SessionId::new()
        ));
        let config = root.join("config");
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let open = |workspace: &Path| WorkspaceOverrides::new(&config, workspace).unwrap();
        let first = open(&a);
        assert!(!first.disabled("one").unwrap());
        first.set_disabled("one", true).unwrap();
        first.set_disabled("one", true).unwrap();
        first.set_disabled("two", true).unwrap();

        let reopened = open(&a.join("."));
        let other = open(&b);
        let mut entry = Entry::default();
        other.apply("one", &mut entry).unwrap();
        assert!(entry.availability.enabled());
        reopened.apply("one", &mut entry).unwrap();
        assert_eq!(entry.availability.label(), "Off here");
        entry.availability.global_disabled = true;
        assert_eq!(entry.availability.label(), "Off globally");
        entry.availability.global_disabled = false;
        let servers = mcp::start(vec![("one".into(), entry)]).await;
        // The default entry has no endpoint or command; a probe would fail rather than return Disabled.
        assert!(matches!(servers[0].status, Status::Disabled));

        reopened.set_disabled("one", false).unwrap();
        reopened.set_disabled("one", false).unwrap();
        assert!(!first.disabled("one").unwrap());
        assert!(first.disabled("two").unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}
