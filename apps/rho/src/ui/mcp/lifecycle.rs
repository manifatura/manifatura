//! Applies picker outcomes and manages the UI's MCP connections and sign-in.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::task::{AbortHandle, Id, JoinError};

use super::{Outcome, Scope};
use crate::ui::view::{Item, Level};
use crate::ui::{App, listing};

/// What a server started or signed in to from `/mcp` reports.
pub(in crate::ui) enum McpEvent {
    Started(String, Id, crate::mcp::Status),
    SignedIn(String, Result<(), String>),
}

/// A sign-in to an MCP server, waiting for the browser or for the address it ended on to be pasted.
pub(in crate::ui) struct McpSignIn {
    pub(in crate::ui) name: String,
    pub(in crate::ui) url: String,
    paste: manifatura::mcp::oauth::Paste,
    /// What is typed or pasted, and why the last one was refused.
    pub(in crate::ui) address: String,
    pub(in crate::ui) problem: Option<String>,
    pub(in crate::ui) started: std::time::Instant,
    task: tokio::task::JoinHandle<()>,
}

impl App {
    /// Does what the `/mcp` list asked.
    pub(in crate::ui) async fn mcp_outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Close => self.modal = None,
            Outcome::Tools(name) => {
                self.modal = None;
                let Some(server) = self.server(&name) else {
                    return;
                };
                // The server's tools, in the command bar: each by the name its server gives it.
                let entries: Vec<listing::Entry> = server
                    .tools()
                    .iter()
                    .map(|tool| {
                        let shown = tool
                            .remote_origin()
                            .map_or(tool.name(), |(_, original)| original);
                        let about = tool.spec().description.lines().next().unwrap_or_default();
                        listing::Entry::new("tools", shown, about).facts(tool.name())
                    })
                    .collect();
                let reach = match entries.len() {
                    1 => "1 tool".to_owned(),
                    n => format!("{n} tools"),
                };
                self.modal = Some(crate::ui::Modal::Listing(listing::Listing::new(
                    format!("servers › {name} › tools"),
                    reach,
                    entries,
                )));
            }
            Outcome::Reconnect(name) => self.reconnect(&name),
            Outcome::SignIn(name) => self.mcp_sign_in(&name).await,
            Outcome::Disable(name, scope, off) => self.set_mcp_disabled(&name, scope, off),
        }
    }

    fn set_mcp_disabled(&mut self, name: &str, scope: Scope, off: bool) {
        let Some(ready) = &self.ready else { return };
        let Some(server) = self.server(name) else {
            return;
        };
        let before = server.availability;
        let Some(after) = scope.change(before, off) else {
            return;
        };
        let saved = match scope {
            Scope::Workspace => {
                let config = ready
                    .config_path
                    .parent()
                    .expect("config path has a parent");
                crate::paths::McpOverrides::new(config, &ready.cwd)
                    .and_then(|settings| settings.set_disabled(name, off))
            }
            Scope::Global => crate::paths::set_mcp_disabled(&ready.config_path, name, off)
                .and_then(|found| {
                    anyhow::ensure!(
                        found,
                        "no MCP server {name} in {}",
                        ready.config_path.display()
                    );
                    Ok(())
                }),
        };
        if let Err(error) = saved {
            self.view.notice(Level::Error, format!("{error:#}"));
            return;
        }
        if let Some(server) = self.server_mut(name) {
            server.availability = after;
        }
        if before.enabled() && !after.enabled() {
            self.cancel_initial_mcp(name);
            if let Some(task) = self.reconnecting_servers.remove(name) {
                task.abort();
            }
            self.set_status(name, crate::mcp::Status::Disabled);
        } else if !before.enabled() && after.enabled() {
            self.reconnect(name);
        }
        self.view.push(Item::Record {
            kind: "mcp".into(),
            text: format!("{name} · {}", after.label()),
            note: match scope {
                Scope::Workspace => "workspace setting",
                Scope::Global => "global setting",
            }
            .into(),
        });
    }

    pub(in crate::ui) fn server(&self, name: &str) -> Option<&crate::mcp::Server> {
        self.ready
            .as_ref()?
            .servers
            .iter()
            .find(|server| server.name == name)
    }

    fn server_mut(&mut self, name: &str) -> Option<&mut crate::mcp::Server> {
        self.ready
            .as_mut()?
            .servers
            .iter_mut()
            .find(|server| server.name == name)
    }

    /// Starts enabled servers alongside local preparation, without waiting for either here.
    pub(in crate::ui) fn start_mcp(&mut self, entries: &[(String, crate::mcp::Entry)]) {
        let tokens = crate::mcp::tokens();
        for (name, entry) in entries
            .iter()
            .filter(|(_, entry)| entry.availability.enabled())
        {
            let (server, entry, tokens) = (name.clone(), entry.clone(), tokens.clone());
            let task = self
                .opening_mcp
                .spawn(async move { crate::mcp::connect(&server, &entry, &tokens).await });
            self.opening_servers.insert(task.id(), (name.clone(), task));
        }
    }

    fn cancel_initial_mcp(&mut self, name: &str) {
        let id = self
            .opening_servers
            .iter()
            .find_map(|(id, (server, _))| (server == name).then_some(*id));
        if let Some((_, task)) = id.and_then(|id| self.opening_servers.remove(&id)) {
            task.abort();
        }
    }

    pub(in crate::ui) fn initial_mcp_finished(
        &mut self,
        result: Result<(Id, crate::mcp::Status), JoinError>,
    ) {
        let id = match &result {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        // If it was turned off, don't apply an old result, even if it was turned back on.
        let Some((name, _)) = self.opening_servers.remove(&id) else {
            return;
        };
        let status = match result {
            Ok((_, status)) => status,
            Err(error) => crate::mcp::Status::Failed(format!("mcp {name}: {error}")),
        };
        match &status {
            crate::mcp::Status::NeedsSignIn => self.view.notice(
                Level::Warn,
                format!("mcp {name} asks you to sign in: /mcp, or `rho mcp login {name}`"),
            ),
            crate::mcp::Status::Failed(problem) => self.view.notice(Level::Warn, problem.clone()),
            _ => {}
        }
        self.set_status(&name, status);
    }

    /// Starts `name` again, in the background; [`McpEvent::Started`] reports where it stands.
    fn reconnect(&mut self, name: &str) {
        let Some(server) = self
            .server(name)
            .filter(|server| server.availability.enabled())
        else {
            return;
        };
        let entry = crate::mcp::Entry {
            config: server.config.clone(),
            availability: server.availability,
            guidance: server.guidance,
            description: server.description.clone(),
            jail: server.jail.clone(),
        };
        self.set_status(name, crate::mcp::Status::Starting);
        let (send, connecting) = (self.mcp_events.0.clone(), name.to_owned());
        let task = tokio::spawn(async move {
            let status = crate::mcp::connect(&connecting, &entry, &crate::mcp::tokens()).await;
            let _ = send.send(McpEvent::Started(connecting, tokio::task::id(), status));
        });
        if let Some(old) = self
            .reconnecting_servers
            .insert(name.to_owned(), task.abort_handle())
        {
            old.abort();
        }
    }

    /// Opens the sign-in to `name` in the browser; the address it ends on may also be pasted in the composer.
    async fn mcp_sign_in(&mut self, name: &str) {
        let Some(server) = self
            .server(name)
            .filter(|server| server.availability.enabled())
        else {
            return;
        };
        let config = server.config.clone();
        let login = match crate::mcp::login(name, &config).await {
            Ok(login) => login,
            Err(error) => {
                self.view.notice(Level::Error, format!("{error:#}"));
                return;
            }
        };
        if matches!(self.modal, Some(crate::ui::Modal::Mcp(_))) {
            self.modal = None;
        }
        crate::cli::open_browser(login.url());
        let (url, paste) = (login.url().to_owned(), login.paste());
        let (send, owner) = (self.mcp_events.0.clone(), name.to_owned());
        let task = tokio::spawn(async move {
            let done = login.finish().await.map_err(String::from);
            let _ = send.send(McpEvent::SignedIn(owner, done));
        });
        self.mcp_sign = Some(McpSignIn {
            name: name.to_owned(),
            url,
            paste,
            address: String::new(),
            problem: None,
            started: std::time::Instant::now(),
            task,
        });
    }

    /// A key while a sign-in waits: the address is typed or pasted into its block, Enter uses it, Esc cancels.
    pub(in crate::ui) fn sign_in_key(&mut self, key: KeyEvent) {
        let Some(sign) = &mut self.mcp_sign else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                sign.task.abort();
                let name = sign.name.clone();
                self.mcp_sign = None;
                self.view
                    .notice(Level::Info, format!("stopped signing in to {name}"));
            }
            KeyCode::Char('c') if ctrl => {
                sign.task.abort();
                self.mcp_sign = None;
            }
            KeyCode::Enter if !sign.address.trim().is_empty() => {
                let address = sign.address.trim().to_owned();
                if !crate::mcp::is_callback(&address) {
                    sign.problem = Some(
                        "that is not the address the sign-in ends on: it starts http://127.0.0.1: or \
                         http://localhost: and has a code"
                            .into(),
                    );
                    return;
                }
                match sign.paste.submit(&address) {
                    Ok(()) => sign.problem = None,
                    Err(problem) => sign.problem = Some(problem.to_string()),
                }
            }
            KeyCode::Backspace => {
                sign.address.pop();
            }
            KeyCode::Char(c) if !ctrl => sign.address.push(c),
            _ => {}
        }
    }

    /// Sets where `name` stands, and gives the agent its tools, or takes them away.
    pub(in crate::ui) fn set_status(&mut self, name: &str, status: crate::mcp::Status) {
        let Some(ready) = &mut self.ready else { return };
        let Some(server) = ready.servers.iter_mut().find(|s| s.name == name) else {
            return;
        };
        ready.mcp_connections.update(name, &status);
        server.status = status;
        let tools = match &server.status {
            crate::mcp::Status::Connected(started) => started.tools.clone(),
            _ => Vec::new(),
        };
        ready.agent = crate::agent::with_server_tools(
            ready.agent.clone(),
            name,
            &tools,
            &ready.base.text,
            &ready.context,
            &ready.skills,
            &ready.cwd,
        );
        self.subscribe_when_ready();
    }

    pub(in crate::ui) async fn mcp_event(&mut self, event: McpEvent) {
        match event {
            McpEvent::Started(name, id, status) => {
                // Ignore a cancelled or superseded connection, even if the server is enabled again.
                if self.reconnecting_servers.get(&name).map(AbortHandle::id) != Some(id) {
                    return;
                }
                self.reconnecting_servers.remove(&name);
                let record = |text: &str, note: String| Item::Record {
                    kind: "mcp".into(),
                    text: format!("{name} · {text}"),
                    note,
                };
                let item = match &status {
                    crate::mcp::Status::Connected(started) => {
                        let n = started.tools.len();
                        record(
                            "connected",
                            format!("{n} tool{}", if n == 1 { "" } else { "s" }),
                        )
                    }
                    crate::mcp::Status::NeedsSignIn => {
                        record("needs sign-in", "/mcp to sign in".into())
                    }
                    crate::mcp::Status::Failed(problem) => {
                        Item::Notice(Level::Error, problem.clone())
                    }
                    _ => return,
                };
                self.set_status(&name, status);
                self.view.push(item);
            }
            McpEvent::SignedIn(name, done) => {
                if self.mcp_sign.as_ref().is_some_and(|s| s.name == name) {
                    self.mcp_sign = None;
                }
                match done {
                    Ok(()) => {
                        self.view.push(Item::Record {
                            kind: "sign in".into(),
                            text: name.clone(),
                            note: "connecting".into(),
                        });
                        self.reconnect(&name);
                    }
                    Err(problem) => self.view.notice(Level::Error, problem),
                }
            }
        }
    }
}
