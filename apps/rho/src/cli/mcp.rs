//! The `rho mcp` subcommands for configuring servers and managing sign-in.

use std::collections::BTreeMap;
use std::io::IsTerminal;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use manifatura::mcp::oauth::TokenStore;

use super::{open_browser, read_pasted};
use crate::mcp::{self, Status};
use crate::paths::{self, NewServer};

#[derive(Subcommand)]
pub(crate) enum Mcp {
    /// Add a server: `rho mcp add exa --url https://mcp.exa.ai/mcp`, or `rho mcp add fs -- npx -y
    /// @modelcontextprotocol/server-filesystem .`
    Add {
        /// What to call it; its tools are named after it (`mcp__<name>__*` in rules).
        name: String,
        /// The server's streamable HTTP endpoint.
        #[arg(long, conflicts_with = "command")]
        url: Option<String>,
        /// Registered OAuth loopback path (default /callback).
        #[arg(long, requires = "url")]
        redirect_path: Option<String>,
        /// A header for every request to the URL (repeatable).
        #[arg(long = "header", value_name = "NAME=VALUE", requires = "url")]
        headers: Vec<String>,
        /// A header set to an environment variable's value, so the key stays out of the config (repeatable).
        #[arg(long = "env-header", value_name = "NAME=VAR", requires = "url")]
        env_headers: Vec<String>,
        /// An environment variable for the program (repeatable).
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Offer its tools directly, rather than through find_tools.
        #[arg(long)]
        eager: bool,
        /// Replace a server of the same name.
        #[arg(long)]
        replace: bool,
        /// The program to run, after `--`.
        #[arg(last = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Every server, probing only those enabled in this workspace.
    #[command(alias = "ls")]
    List,
    /// One server's settings, and whether it is signed in.
    Get { name: String },
    /// Remove a server, and forget its sign-in.
    #[command(alias = "rm")]
    Remove { name: String },
    /// Sign in to a server that asks for it.
    Login { name: String },
    /// Forget a server's sign-in.
    Logout { name: String },
    /// Enable a server globally, or clear this workspace's override.
    Enable {
        name: String,
        /// Change only the workspace at the current directory.
        #[arg(long)]
        workspace: bool,
    },
    /// Disable a server globally or in this workspace.
    Disable {
        name: String,
        /// Change only the workspace at the current directory.
        #[arg(long)]
        workspace: bool,
    },
}

/// `KEY=VALUE` pairs.
fn pairs(what: &str, items: &[String]) -> Result<BTreeMap<String, String>> {
    items
        .iter()
        .map(|item| match item.split_once('=') {
            Some((k, v)) if !k.trim().is_empty() => Ok((k.trim().to_owned(), v.to_owned())),
            _ => bail!("{what} `{item}` is not NAME=VALUE"),
        })
        .collect()
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || name.contains("__")
    {
        bail!(
            "call the server with letters, digits, - and _ (no __), as its tools are named after it"
        );
    }
    Ok(())
}

fn server(name: &str) -> Result<mcp::Entry> {
    let mut config = paths::config()?;
    config.mcp.remove(name).with_context(|| {
        format!(
            "no MCP server {name} in {}; `rho mcp list` lists them",
            paths::config_path().display()
        )
    })
}

fn overrides() -> Result<paths::McpOverrides> {
    paths::McpOverrides::new(&paths::config_dir(), &std::env::current_dir()?)
}

fn workspace_server(name: &str) -> Result<mcp::Entry> {
    let mut entry = server(name)?;
    overrides()?.apply(name, &mut entry)?;
    Ok(entry)
}

/// One line on where a server stands.
fn describe(name: &str, availability: mcp::Availability, status: &Status) -> (char, String) {
    match status {
        Status::Connected(started) => {
            let n = started.tools.len();
            (
                '✓',
                format!("connected · {n} tool{}", if n == 1 { "" } else { "s" }),
            )
        }
        Status::NeedsSignIn => ('!', format!("asks you to sign in: rho mcp login {name}")),
        Status::Failed(problem) => (
            '✗',
            format!("failed: {}", problem.lines().next().unwrap_or_default()),
        ),
        Status::Disabled => ('○', availability.label().into()),
        Status::Starting => ('…', "starting".into()),
    }
}

/// Signs in to `name`, through the browser or an address pasted in the terminal.
async fn sign_in_to(name: &str, config: &manifatura::mcp::ServerConfig) -> Result<()> {
    let login = mcp::login(name, config).await?;
    println!("Sign in to {name} in your browser:\n\n  {}\n", login.url());
    println!(
        "If the browser runs on another machine, sign in there, then paste the address it ends on here.\n"
    );
    let pasted = login.paste();
    read_pasted(move |url| pasted.submit(url).map_err(String::from));
    open_browser(login.url());
    login.finish().await.map_err(anyhow::Error::msg)?;
    println!("Signed in to {name}.");
    Ok(())
}

pub(crate) async fn run(command: Mcp) -> Result<()> {
    let path = paths::config_path();
    match command {
        Mcp::Add {
            name,
            url,
            redirect_path,
            headers,
            env_headers,
            env,
            eager,
            replace,
            command,
        } => {
            check_name(&name)?;
            if url.is_none() && command.is_empty() {
                bail!("give the server's --url, or its command after --");
            }
            if url.is_some() && !env.is_empty() {
                bail!("--env is for programs; a URL takes --header or --env-header");
            }
            if let Some(url) = &url {
                check_url(url)?;
            }
            if let Some(path) = &redirect_path {
                manifatura::mcp::oauth::validate_redirect_path(path)?;
            }
            let new = NewServer {
                url,
                redirect_path,
                command,
                env: pairs("--env", &env)?,
                headers: pairs("--header", &headers)?,
                env_headers: pairs("--env-header", &env_headers)?,
                eager,
            };
            if !paths::add_mcp(&path, &name, &new, replace)? {
                bail!(
                    "there is an MCP server {name} already; add --replace to replace it, or `rho mcp remove {name}`"
                );
            }
            println!("Added {name} to {}.", path.display());
            let entry = workspace_server(&name)?;
            let config = entry.config.clone();
            match mcp::connect(&name, &entry, &mcp::tokens()).await {
                Status::NeedsSignIn if std::io::stdin().is_terminal() => {
                    println!("{name} asks you to sign in.");
                    sign_in_to(&name, &config).await?;
                    let status = mcp::connect(&name, &entry, &mcp::tokens()).await;
                    let (mark, text) = describe(&name, entry.availability, &status);
                    println!("{mark} {name}: {text}");
                }
                status => {
                    let (mark, text) = describe(&name, entry.availability, &status);
                    println!("{mark} {name}: {text}");
                }
            }
            Ok(())
        }
        Mcp::List => {
            let config = paths::config()?;
            if config.mcp.is_empty() {
                println!(
                    "No MCP servers yet. Add one: rho mcp add <name> --url <url>, or rho mcp add <name> -- <command>"
                );
                return Ok(());
            }
            let settings = overrides()?;
            let mut entries: Vec<_> = config.mcp.into_iter().collect();
            for (name, entry) in &mut entries {
                settings.apply(name, entry)?;
            }
            let servers = mcp::start(entries).await;
            let width = servers
                .iter()
                .map(|s| s.name.chars().count())
                .max()
                .unwrap_or(0);
            let target = servers
                .iter()
                .map(|s| s.target().chars().count().min(40))
                .max()
                .unwrap_or(0);
            for server in &servers {
                let (mark, text) = describe(&server.name, server.availability, &server.status);
                let shown = crate::ui::clip(&server.target(), 40);
                println!("{mark} {:<width$}  {shown:<target$}  {text}", server.name);
            }
            Ok(())
        }
        Mcp::Get { name } => {
            let entry = workspace_server(&name)?;
            let config = &entry.config;
            println!("{name}");
            if let Some(url) = &config.url {
                println!("  url: {url}");
                for (h, v) in &config.headers {
                    println!("  header {h}: {}", if v.is_empty() { "" } else { "…" });
                }
                for (h, var) in &config.env_headers {
                    let set = if std::env::var_os(var).is_some() {
                        "set"
                    } else {
                        "not set"
                    };
                    println!("  header {h}: from ${var} ({set})");
                }
                let signed_in = mcp::tokens().signed_in(&name, url);
                println!(
                    "  sign-in: {}",
                    if signed_in {
                        "signed in"
                    } else {
                        "not signed in (rho mcp login, if it asks)"
                    }
                );
            }
            if let Some(command) = &config.command {
                println!("  command: {command} {}", config.args.join(" "));
                for (k, v) in &config.env {
                    println!("  env {k}={v}");
                }
                if let Some(cwd) = &config.cwd {
                    println!("  cwd: {}", cwd.display());
                }
            }
            let offered = if config.eager {
                "offered directly"
            } else {
                "found with find_tools"
            };
            println!("  tools: {offered}");
            if config.url.is_none() {
                println!("  runs: {}", entry.jail.describe());
            }
            println!("  availability: {}", entry.availability.label());
            println!("  in {}", path.display());
            Ok(())
        }
        Mcp::Remove { name } => {
            if !paths::remove_mcp(&path, &name)? {
                bail!("no MCP server {name} in {}", path.display());
            }
            mcp::tokens()
                .remove(&name)
                .await
                .map_err(anyhow::Error::msg)?;
            println!("Removed {name} from {}.", path.display());
            Ok(())
        }
        Mcp::Login { name } => {
            let entry = workspace_server(&name)?;
            if !entry.availability.enabled() {
                bail!(
                    "{name}: {}. Enable it before signing in.",
                    entry.availability.label()
                );
            }
            sign_in_to(&name, &entry.config).await?;
            let status = mcp::connect(&name, &entry, &mcp::tokens()).await;
            let (mark, text) = describe(&name, entry.availability, &status);
            println!("{mark} {name}: {text}");
            Ok(())
        }
        Mcp::Logout { name } => {
            server(&name)?;
            if mcp::tokens()
                .remove(&name)
                .await
                .map_err(anyhow::Error::msg)?
            {
                println!("Signed out of {name}.");
            } else {
                println!("{name} was not signed in.");
            }
            Ok(())
        }
        Mcp::Enable { name, workspace } => set_disabled(&path, &name, workspace, false),
        Mcp::Disable { name, workspace } => set_disabled(&path, &name, workspace, true),
    }
}

fn set_disabled(path: &std::path::Path, name: &str, workspace: bool, disabled: bool) -> Result<()> {
    if workspace {
        if server(name)?.availability.global_disabled {
            bail!("{name}: Off globally. Use `rho mcp enable {name}` to enable it globally first.");
        }
        overrides()?.set_disabled(name, disabled)?;
        if disabled {
            println!("Disabled {name} in this workspace.");
        } else {
            println!("Enabled {name} in this workspace.");
        }
        return Ok(());
    }
    if !paths::set_mcp_disabled(path, name, disabled)? {
        bail!("no MCP server {name} in {}", path.display());
    }
    if disabled {
        println!("Disabled {name} globally.");
    } else {
        println!("Enabled {name} globally; workspace overrides still apply.");
    }
    Ok(())
}

/// The URL is one a client can reach: http or https, with a host.
fn check_url(url: &str) -> Result<()> {
    let ok = (url.starts_with("https://") || url.starts_with("http://"))
        && url.split("://").nth(1).is_some_and(|rest| !rest.is_empty());
    if !ok {
        bail!("--url takes an http:// or https:// address, not `{url}`");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::{Parser, error::ErrorKind};

    use super::Mcp;
    use crate::{Cli, Command};

    #[test]
    fn workspace_scope_is_opt_in() {
        let cli = Cli::try_parse_from(["rho", "mcp", "disable", "server", "--workspace"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Mcp {
                command: Mcp::Disable {
                    workspace: true,
                    ..
                }
            })
        ));
        let cli = Cli::try_parse_from(["rho", "mcp", "enable", "server"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Mcp {
                command: Mcp::Enable {
                    workspace: false,
                    ..
                }
            })
        ));
    }

    #[test]
    fn mcp_add_parses_http_and_stdio_options() {
        let cli = Cli::try_parse_from([
            "rho",
            "mcp",
            "add",
            "server",
            "--url",
            "https://example.com/mcp",
            "--header",
            "X-Test=one",
            "--header",
            "X-Other=two",
            "--env-header",
            "X-Key=KEY",
            "--redirect-path",
            "/callback",
            "--eager",
            "--replace",
        ])
        .unwrap();
        let Some(Command::Mcp {
            command:
                Mcp::Add {
                    url,
                    headers,
                    env_headers,
                    redirect_path,
                    eager,
                    replace,
                    command,
                    ..
                },
        }) = cli.command
        else {
            panic!("expected MCP add");
        };
        assert_eq!(url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(headers, ["X-Test=one", "X-Other=two"]);
        assert_eq!(env_headers, ["X-Key=KEY"]);
        assert_eq!(redirect_path.as_deref(), Some("/callback"));
        assert!(eager && replace && command.is_empty());

        let cli = Cli::try_parse_from([
            "rho",
            "mcp",
            "add",
            "server",
            "--env",
            "KEY=value",
            "--",
            "program",
            "--flag",
        ])
        .unwrap();
        assert!(matches!(cli.command, Some(Command::Mcp {
            command: Mcp::Add { url: None, env, command, .. },
        }) if env == ["KEY=value"] && command == ["program", "--flag"]));
    }

    #[test]
    fn mcp_add_preserves_conflicts_requirements_and_help() {
        let error_kind = |args: &[&str]| {
            Cli::try_parse_from(
                ["rho", "mcp", "add", "server"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .err()
            .expect("expected clap to reject the arguments or display help")
            .kind()
        };
        assert_eq!(
            error_kind(&["--url", "https://example.com/mcp", "--", "program"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            error_kind(&["--header", "X-Test=one"]),
            ErrorKind::MissingRequiredArgument
        );

        let help = Cli::try_parse_from(["rho", "mcp", "add", "--help"])
            .err()
            .expect("expected clap to display help");
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        let text = help.to_string();
        assert!(text.contains("The server's streamable HTTP endpoint"));
        assert!(text.contains("The program to run, after `--`"));
    }
}
