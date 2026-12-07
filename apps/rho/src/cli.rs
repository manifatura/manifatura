//! Commands outside the chat and helpers shared by their sign-in flows.

mod mcp;

use std::io::{BufRead, IsTerminal};

use anyhow::{Result, bail};
use clap::Subcommand;

pub(crate) use self::mcp::{Mcp, run as mcp};

#[derive(Subcommand)]
pub(crate) enum Auth {
    /// Choose a provider and connection method.
    Login,
    /// Sign out.
    Logout,
    /// Who is signed in; exits 1 when no one is.
    Status,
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
        provider::{Access, Connection, Connections, Kind},
    };
    let current = Connections::load()?;
    match command {
        Auth::Login => {
            match connect::terminal(&current)? {
                connect::Action::Connect(kind, access) => {
                    if access == Access::ChatGpt {
                        login().await?;
                    }
                    crate::provider::connect(kind, access)?;
                }
                connect::Action::Server { url, key } => {
                    let server = crate::provider::Server::new(&url, key)?;
                    let models = Connections::probe(&server).await?;
                    crate::provider::connect(Kind::Server, Access::Server(server))?;
                    let names: Vec<_> = models.iter().map(|m| m.display_name.as_str()).collect();
                    println!("Models: {}", names.join(", "));
                }
                connect::Action::Disconnect(kind) => {
                    if let Some(Connection::ChatGpt(sign_in)) = current.get(kind) {
                        sign_in.logout(false).await?;
                    }
                    crate::provider::disconnect(kind)?;
                }
                connect::Action::Cancel => return Ok(()),
            }
            println!("{}", Connections::load()?.label());
            Ok(())
        }
        Auth::Logout => {
            if let Some(Connection::ChatGpt(sign_in)) = current.get(Kind::OpenAi) {
                sign_in.logout(false).await?;
            }
            for kind in Kind::ALL {
                crate::provider::disconnect(kind)?;
            }
            println!("Disconnected every provider.");
            Ok(())
        }
        Auth::Status => {
            for connection in current.iter() {
                println!("{}", connection.label());
            }
            if let Some(Connection::ChatGpt(login)) = current.get(Kind::OpenAi)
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
            if current.is_empty() {
                println!("No provider connected.");
                std::process::exit(1);
            }
            Ok(())
        }
    }
}
