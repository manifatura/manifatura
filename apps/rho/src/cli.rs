//! The commands besides the chat: `rho auth` (signing in with ChatGPT) and `rho mcp` (the MCP servers in
//! `config.toml`, and signing in to those that ask).

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use manifatura::mcp::oauth::TokenStore;

use crate::mcp::{self, Status};
use crate::paths::{self, NewServer};

#[derive(Subcommand)]
pub(crate) enum Auth {
    /// Choose a provider and connection method.
    Login,
    /// Sign out.
    Logout,
    /// Who is signed in; exits 1 when no one is.
    Status,
}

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
    /// Every server, started to see where it stands.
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
    /// Start a server again with the others.
    Enable { name: String },
    /// Keep a server in the config without starting it.
    Disable { name: String },
}

/// Opens `url` in the browser, quietly.
pub(crate) fn open_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Reads pasted addresses from the terminal until one is taken, for a sign-in whose browser cannot reach this
/// machine. The thread is left reading when the browser comes back first; the command ends soon after.
fn read_pasted(submit: impl Fn(&str) -> Result<(), String> + Send + 'static) {
    if !std::io::stdin().is_terminal() {
        return;
    }
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { return };
            if line.trim().is_empty() {
                continue;
            }
            match submit(&line) {
                Ok(()) => return,
                Err(problem) => {
                    eprintln!("{problem}; paste the whole address from the browser's address bar");
                }
            }
        }
    });
}

/// Signs in with ChatGPT. A pasted callback also works when the browser is on another machine.
async fn login() -> Result<()> {
    let sign_in = crate::provider::chatgpt();
    let login = sign_in.login().await?;
    println!(
        "Sign in with ChatGPT in your browser:\n\n  {}\n",
        login.url()
    );
    println!(
        "If the browser runs on another machine, sign in there, then paste the address it ends on here.\n"
    );
    let pasted = login.paste();
    read_pasted(move |url| pasted.submit(url).map_err(|e| e.to_string()));
    open_browser(login.url());
    let account = login.finish().await?;
    println!(
        "Signed in as {}.",
        account.email.as_deref().unwrap_or(&account.subject)
    );
    if !account.plan_usage {
        bail!("rho may not use your plan yet: sign in again and allow it");
    }
    Ok(())
}

pub(crate) async fn auth(command: Auth) -> Result<()> {
    use crate::{
        connect,
        provider::{Connection, Method, choose},
    };
    let current = Connection::load()?;
    match command {
        Auth::Login => {
            if let connect::Action::Choose(method, key) = connect::terminal(&current)? {
                if method == Method::ChatGpt {
                    login().await?;
                }
                choose(method, key)?;
                println!("{}", Connection::load()?.label());
            }
            Ok(())
        }
        Auth::Logout => {
            if let Connection::ChatGpt(sign_in) = current {
                sign_in.logout(false).await?;
            }
            choose(Method::Disconnected, None)?;
            println!("Disconnected.");
            Ok(())
        }
        Auth::Status => {
            println!("{}", current.label());
            if let Connection::ChatGpt(login) = &current
                && let Some(account) = login.account()
            {
                println!(
                    "Signed in as {}.",
                    account.email.as_deref().unwrap_or(&account.subject)
                );
                if !account.plan_usage {
                    println!("Plan usage is not allowed; sign in again and allow it.");
                }
            }
            if matches!(current, Connection::Disconnected) {
                std::process::exit(1);
            }
            Ok(())
        }
    }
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

/// One line on where a server stands.
fn describe(name: &str, status: &Status) -> (char, String) {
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
        Status::Disabled => ('○', "disabled: rho mcp enable to start it".into()),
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

pub(crate) async fn mcp(command: Mcp) -> Result<()> {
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
            let entry = server(&name)?;
            let config = entry.config.clone();
            match mcp::connect(&name, &entry, &mcp::tokens()).await {
                Status::NeedsSignIn if std::io::stdin().is_terminal() => {
                    println!("{name} asks you to sign in.");
                    sign_in_to(&name, &config).await?;
                    let (mark, text) =
                        describe(&name, &mcp::connect(&name, &entry, &mcp::tokens()).await);
                    println!("{mark} {name}: {text}");
                }
                status => {
                    let (mark, text) = describe(&name, &status);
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
            let servers = mcp::start(config.mcp.into_iter().collect()).await;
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
                let (mark, text) = describe(&server.name, &server.status);
                let shown = crate::ui::clip(&server.target(), 40);
                println!("{mark} {:<width$}  {shown:<target$}  {text}", server.name);
            }
            Ok(())
        }
        Mcp::Get { name } => {
            let entry = server(&name)?;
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
            if entry.disabled {
                println!("  disabled");
            }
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
            let entry = server(&name)?;
            sign_in_to(&name, &entry.config).await?;
            let (mark, text) = describe(&name, &mcp::connect(&name, &entry, &mcp::tokens()).await);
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
        Mcp::Enable { name } => set_disabled(&path, &name, false),
        Mcp::Disable { name } => set_disabled(&path, &name, true),
    }
}

fn set_disabled(path: &std::path::Path, name: &str, disabled: bool) -> Result<()> {
    if !paths::set_mcp_disabled(path, name, disabled)? {
        bail!("no MCP server {name} in {}", path.display());
    }
    if disabled {
        println!("Disabled {name}: rho starts without it.");
    } else {
        println!("Enabled {name}: rho starts it again.");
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
