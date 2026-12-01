//! Edits MCP server entries in Rho's TOML config.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use toml_edit::{Array, DocumentMut, Item, Table};

use super::edit;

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
