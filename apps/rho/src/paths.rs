//! Where rho keeps things: `config.toml` (settings, rules, MCP servers), its own `AGENTS.md`,
//! skills and agents in `$XDG_CONFIG_HOME/rho` (or `~/.config/rho`), and each directory's sessions in `$XDG_DATA_HOME/rho/sessions` (or `~/.local/share/rho`).

mod mcp;

use std::path::{Path, PathBuf};

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use manifatura::policy::{Rule, Rules};
use manifatura::skills::Visibility;
use serde::Deserialize;
use toml_edit::{Array, DocumentMut, Item, Table};

pub(crate) use self::mcp::{
    NewServer, WorkspaceOverrides, WorkspaceOverrides as McpOverrides, add_mcp, remove_mcp,
    set_mcp_disabled,
};

/// The identity of an opened folder after canonicalization.
pub(crate) fn workspace_key(canonical: &Path) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(canonical.as_os_str().as_encoded_bytes())
    )
}

/// A project's own config: rules (what they grant once you trust the workspace) and skill
/// visibility.
pub(crate) const PROJECT_CONFIG: &str = ".rho/config.toml";

/// Your own rules for one workspace, which "always allow … in this workspace" writes.
pub(crate) const LOCAL_CONFIG: &str = ".rho/config.local.toml";

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `$name` when it is an absolute path, else `fallback` under the home directory.
fn base(name: &str, fallback: &str) -> PathBuf {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}

/// rho's config directory.
/// rho's cache: `$XDG_CACHE_HOME/rho`, or `~/.cache/rho`.
pub(crate) fn cache_dir() -> PathBuf {
    base("XDG_CACHE_HOME", ".cache").join("rho")
}

pub(crate) fn config_dir() -> PathBuf {
    base("XDG_CONFIG_HOME", ".config").join("rho")
}

/// Where this directory's sessions are kept.
pub(crate) fn sessions_dir(cwd: &Path) -> PathBuf {
    base("XDG_DATA_HOME", ".local/share")
        .join("rho/sessions")
        .join(slug(cwd))
}

/// Where this directory's snapshots are kept: a git repository of rho's own, beside the sessions.
pub(crate) fn snapshots_dir(cwd: &Path) -> PathBuf {
    base("XDG_DATA_HOME", ".local/share")
        .join("rho/snapshots")
        .join(format!("{}.git", slug(cwd)))
}

/// Where this directory's durable tool-call journals are kept, beside the sessions.
pub(crate) fn journal_dir(cwd: &Path) -> PathBuf {
    base("XDG_DATA_HOME", ".local/share")
        .join("rho/journals")
        .join(slug(cwd))
}
/// Where the tokens of MCP servers signed in to are kept.
pub(crate) fn mcp_tokens() -> PathBuf {
    base("XDG_DATA_HOME", ".local/share").join("rho/mcp-tokens.json")
}

/// A directory name for a path: `/Users/me/src/app` is `Users-me-src-app`.
pub(crate) fn slug(path: &Path) -> String {
    let mut slug = String::new();
    for c in path.to_string_lossy().chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_owned()
}

/// `config.toml`: everything rho is configured with, in one file.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    /// The model new sessions start on; `rho models` lists the plan's.
    pub(crate) model: Option<String>,
    /// The effort new sessions start on, when their model has it.
    pub(crate) effort: Option<String>,
    /// The model's context window in tokens, which compaction measures against.
    pub(crate) context_window: Option<u32>,
    /// Enable transcript scrolling and clicks. Defaults to true; keyboard paging works without it.
    pub(crate) mouse: Option<bool>,
    /// A theme filename stem, or `terminal` (the default).
    pub(crate) theme: Option<String>,
    /// Start with the sidebar open (Ctrl-B toggles it).
    pub(crate) sidebar: Option<bool>,
    /// How much of each call the scrollback shows: `normal` (the default) or `verbose`.
    pub(crate) verbosity: Option<Verbosity>,
    /// Other agents' folders to read too: `claude` reads `.claude/skills` and `~/.claude/skills`.
    #[serde(default)]
    pub(crate) compat: Vec<Compat>,
    /// Additional user skill directories, relative to this config file unless absolute or under `~/`.
    #[serde(default)]
    pub(crate) skill_dirs: Vec<PathBuf>,
    /// What may run without asking, what asks, what never runs.
    #[serde(default)]
    pub(crate) rules: Rules,
    /// MCP servers, by name.
    #[serde(default)]
    pub(crate) mcp: BTreeMap<String, crate::mcp::Entry>,
    /// How the agent's commands run.
    #[serde(default)]
    pub(crate) commands: Commands,
    /// Your hooks: programs run on an event.
    #[serde(default)]
    pub(crate) hooks: crate::hooks::HooksConfig,
}

/// How much of each call the scrollback shows: `verbosity` in `config.toml`, `/verbosity`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Verbosity {
    /// Grouped exploration, full patch diffs and short command and subagent results.
    #[default]
    Normal,
    /// Each call with its output.
    Verbose,
}

impl Verbosity {
    /// The levels, by name, and what each shows.
    pub(crate) const ALL: [(Verbosity, &'static str, &'static str); 2] = [
        (
            Verbosity::Normal,
            "normal",
            "grouped exploration, full diffs, commands and failures",
        ),
        (
            Verbosity::Verbose,
            "verbose",
            "each call with its output, up to 200 lines",
        ),
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Verbose => "verbose",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, n, _)| *n == name)
            .map(|(level, _, _)| *level)
    }
}

/// `[commands]`: how the agent's commands run.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Commands {
    #[serde(default)]
    pub(crate) env: CommandEnv,
}

/// `[commands.env]`: which of your variables the agent's commands get, in or out of the sandbox. They are yours
/// to share: the model can read any variable a command gets.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandEnv {
    /// `all` (the default), `core` (`PATH HOME USER LANG LC_ALL TERM`) or `none`.
    #[serde(default = "inherit_all")]
    pub(crate) inherit: manifatura::tools::Inherit,
    /// More variables, beyond what is inherited: names, or patterns with `*` (`UV_INDEX_*`).
    #[serde(default)]
    pub(crate) pass: Vec<String>,
    /// Variables commands never get, by name or pattern (`*_API_KEY`).
    #[serde(default)]
    pub(crate) exclude: Vec<String>,
}

fn inherit_all() -> manifatura::tools::Inherit {
    manifatura::tools::Inherit::All
}

impl Default for CommandEnv {
    fn default() -> Self {
        Self {
            inherit: inherit_all(),
            pass: Vec::new(),
            exclude: Vec::new(),
        }
    }
}

impl CommandEnv {
    /// `local`, passing commands what this asks for.
    pub(crate) fn apply(&self, local: manifatura::tools::Local) -> manifatura::tools::Local {
        let local = local.inherit_env(self.inherit);
        let local = self.pass.iter().fold(local, |l, p| l.pass_env(p.clone()));
        self.exclude
            .iter()
            .fold(local, |l, p| l.exclude_env(p.clone()))
    }
}

/// Another agent whose folders rho also reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Compat {
    Claude,
}

/// A project's `.rho/config.toml`: rules and skill visibility.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectConfig {
    #[serde(default)]
    pub(crate) rules: Rules,
    /// Who sees each skill in this project (`/skills` writes it): `name-only`, `user-only` or `off`.
    #[serde(default)]
    pub(crate) skills: BTreeMap<String, Visibility>,
    /// Refused: hooks come only from your own config.
    #[serde(default, rename = "hooks")]
    _hooks: Option<crate::hooks::NotHere>,
}

/// A workspace's `.rho/config.local.toml`: your rules for it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalConfig {
    #[serde(default)]
    pub(crate) rules: Rules,
    /// Refused: hooks come only from your own config.
    #[serde(default, rename = "hooks")]
    _hooks: Option<crate::hooks::NotHere>,
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Reads a config file; an empty one when it does not exist.
fn parse<T: Default + serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    match read(path)? {
        Some(text) => toml::from_str(&text).with_context(|| format!("reading {}", path.display())),
        None => Ok(T::default()),
    }
}

/// Your `config.toml`.
pub(crate) fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub(crate) fn config() -> Result<Config> {
    parse(&config_path())
}

/// The project's `.rho/config.toml`, under `cwd`.
pub(crate) fn project_config(cwd: &Path) -> Result<ProjectConfig> {
    parse(&cwd.join(PROJECT_CONFIG))
}

/// The workspace's `.rho/config.local.toml`, under `cwd`.
pub(crate) fn local_config(cwd: &Path) -> Result<LocalConfig> {
    parse(&cwd.join(LOCAL_CONFIG))
}

/// Writes who sees each skill under `[skills]` in `path`, leaving out those that are on and keeping the rest of
/// the file as it is.
pub(crate) fn save_skills(path: &Path, visibility: &BTreeMap<String, Visibility>) -> Result<()> {
    let mut doc: DocumentMut = read(path)?
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("reading {}", path.display()))?;
    // A new table goes after the others, so the file keeps its order.
    let mut table = Table::new();
    table.set_position(Some(isize::MAX));
    for (name, seen) in visibility {
        if *seen != Visibility::On {
            table.insert(name, toml_edit::value(seen.as_str()));
        }
    }
    if table.is_empty() {
        doc.remove("skills");
    } else {
        doc.insert("skills", Item::Table(table));
    }
    write(path, &doc.to_string())
}

/// Sets `theme` in `path`, keeping the rest of the file as it is.
pub(crate) fn save_theme(path: &Path, theme: &str) -> Result<()> {
    save_setting(path, "theme", theme)
}

/// Sets `verbosity` in `path`, keeping the rest of the file as it is.
pub(crate) fn save_verbosity(path: &Path, verbosity: &str) -> Result<()> {
    save_setting(path, "verbosity", verbosity)
}

fn save_setting(path: &Path, key: &str, value: &str) -> Result<()> {
    let mut doc: DocumentMut = read(path)?
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("reading {}", path.display()))?;
    doc.insert(key, toml_edit::value(value));
    write(path, &doc.to_string())
}

/// Sets `model` and `effort` in `path`, the config new sessions start from, keeping the rest of the file as it is.
/// No effort leaves the model's own default.
pub(crate) fn save_choice(path: &Path, model: &str, effort: Option<&str>) -> Result<()> {
    let mut doc: DocumentMut = read(path)?
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("reading {}", path.display()))?;
    doc.insert("model", toml_edit::value(model));
    match effort {
        Some(effort) => doc.insert("effort", toml_edit::value(effort)),
        None => doc.remove("effort"),
    };
    write(path, &doc.to_string())
}

fn edit(path: &Path, change: impl FnOnce(&mut DocumentMut) -> Result<bool>) -> Result<bool> {
    let mut doc: DocumentMut = read(path)?
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("reading {}", path.display()))?;
    let changed = change(&mut doc)?;
    if changed {
        write(path, &doc.to_string())?;
    }
    Ok(changed)
}

/// Adds `rule` to the `allow` list under `[rules]` in `path`, keeping the rest of the file as it is.
pub(crate) fn remember(path: &Path, rule: &Rule) -> Result<()> {
    let mut doc: DocumentMut = read(path)?
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("reading {}", path.display()))?;
    let rules = doc
        .entry("rules")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .context("`rules` is not a table")?;
    let allow = rules
        .entry("allow")
        .or_insert_with(|| Item::Value(Array::new().into()))
        .as_array_mut()
        .context("`rules.allow` is not a list")?;
    let text = rule.to_string();
    if allow.iter().any(|v| v.as_str() == Some(text.as_str())) {
        return Ok(());
    }
    allow.push(text);
    write(path, &doc.to_string())
}

fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// Folds the files rho used to keep apart into `config.toml`: `rules.toml` and `mcp.toml` beside yours, and a
/// project's `.rho/rules.toml`. Each old file is kept as `.bak`. What happened, for the screen.
pub(crate) fn migrate(cwd: &Path) -> Vec<String> {
    let user = config_path();
    let moves = [
        (config_dir().join("rules.toml"), user.clone(), "rules", None),
        (config_dir().join("mcp.toml"), user, "mcp", Some("servers")),
        (
            cwd.join(".rho/rules.toml"),
            cwd.join(PROJECT_CONFIG),
            "rules",
            None,
        ),
    ];
    let mut notices = Vec::new();
    for (old, config, key, inner) in moves {
        match fold(&old, &config, key, inner) {
            Ok(Some(notice)) => notices.push(notice),
            Ok(None) => {}
            Err(error) => notices.push(format!("{error:#}")),
        }
    }
    notices
}

/// Moves `old` (or its `inner` table) under `[key]` in `config`.
fn fold(old: &Path, config: &Path, key: &str, inner: Option<&str>) -> Result<Option<String>> {
    let Some(text) = read(old)? else {
        return Ok(None);
    };
    let from: DocumentMut = text
        .parse()
        .with_context(|| format!("reading {}", old.display()))?;
    let table = match inner {
        Some(inner) => from
            .get(inner)
            .and_then(Item::as_table)
            .cloned()
            .unwrap_or_default(),
        None => from.as_table().clone(),
    };
    let mut doc: DocumentMut = read(config)?
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("reading {}", config.display()))?;
    if doc.contains_key(key) {
        return Ok(Some(format!(
            "{} is no longer read: move it under [{key}] in {}, which already has one",
            old.display(),
            config.display()
        )));
    }
    let mut table = table;
    table.set_implicit(true);
    doc.insert(key, Item::Table(table));
    write(config, &doc.to_string())?;
    let backup = old.with_extension("toml.bak");
    std::fs::rename(old, &backup).with_context(|| format!("renaming {}", old.display()))?;
    Ok(Some(format!(
        "moved {} under [{key}] in {}; the old file is {}",
        old.display(),
        config.display(),
        backup.display()
    )))
}

/// `path` for people: under the home directory, as `~/…`.
pub(crate) fn tilde(path: &Path) -> String {
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) if !home.as_os_str().is_empty() && path.starts_with(&home) => {
            let rest = path.strip_prefix(&home).unwrap_or(path);
            if rest.as_os_str().is_empty() {
                "~".to_owned()
            } else {
                format!("~/{}", rest.display())
            }
        }
        _ => path.display().to_string(),
    }
}

/// `path` with a leading `~` as the home directory.
pub(crate) fn expand_home(path: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match (path.strip_prefix('~'), home) {
        (Some(rest), Some(home)) => home.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_becomes_a_slug() {
        assert_eq!(
            slug(Path::new("/Users/me/src/my app")),
            "Users-me-src-my-app"
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rho-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn remembered_rules_join_the_allow_list_once_and_keep_the_file() {
        let dir = scratch("remember");
        let path = dir.join("config.toml");
        let text = "# mine\nmodel = \"m\"\n\n[rules]\ndeny = [\"exec_command(git push --force)\"] # never\n";
        std::fs::write(&path, text).unwrap();
        let rule = Rule::resource("exec_command", "git commit");
        remember(&path, &rule).unwrap();
        remember(&path, &rule).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.starts_with("# mine\n") && written.contains("# never"),
            "{written}"
        );
        let config: Config = toml::from_str(&written).unwrap();
        assert_eq!(config.rules.allow, ["exec_command(git commit)"]);
        assert_eq!(config.rules.deny, ["exec_command(git push --force)"]);
        // A file that does not exist yet gets the table.
        remember(&dir.join("new.toml"), &rule).unwrap();
        let config: Config = parse(&dir.join("new.toml")).unwrap();
        assert_eq!(config.rules.allow, ["exec_command(git commit)"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_file_holds_settings_rules_and_servers() {
        let config: Config = toml::from_str(
            r#"
model = "m"
effort = "high"
compat = ["claude"]

[rules]
allow = ["mcp__exa__*"]

[mcp.exa]
url = "https://mcp.exa.ai/mcp"
env_headers = { x-api-key = "EXA_API_KEY" }
eager = true

[mcp.fs]
command = "npx"
args = ["-y", "server-filesystem"]

"#,
        )
        .unwrap();
        assert_eq!(config.compat, [Compat::Claude]);
        assert_eq!(config.rules.allow, ["mcp__exa__*"]);
        let exa = &config.mcp["exa"];
        assert_eq!(
            (exa.config.url.as_deref(), exa.config.eager),
            (Some("https://mcp.exa.ai/mcp"), true)
        );
        assert_eq!(exa.config.env_headers["x-api-key"], "EXA_API_KEY");
        assert_eq!(config.mcp["fs"].config.command.as_deref(), Some("npx"));
        // Model defaults belong in the user's config.
        assert!(toml::from_str::<ProjectConfig>("model = \"m\"\n").is_err());
    }

    #[test]
    fn skill_choices_are_saved_for_the_project() {
        let dir = scratch("skill-choices");
        let path = dir.join("config.toml");
        std::fs::write(&path, "# ours\n[rules]\ndeny = []\n").unwrap();
        let choices = BTreeMap::from([
            ("deploy".to_string(), Visibility::Off),
            ("tour".to_string(), Visibility::On),
            ("legacy".to_string(), Visibility::NameOnly),
        ]);
        save_skills(&path, &choices).unwrap();
        let project: ProjectConfig = parse(&path).unwrap();
        assert_eq!(
            project.skills,
            BTreeMap::from([
                ("deploy".to_string(), Visibility::Off),
                ("legacy".to_string(), Visibility::NameOnly),
            ])
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("# ours")
        );
        save_skills(&path, &BTreeMap::new()).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("[skills]"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_last_choice_is_where_new_sessions_start() {
        let dir = scratch("model-choice");
        let path = dir.join("config.toml");
        std::fs::write(&path, "# ours\nmouse = true\n\n[rules]\ndeny = []\n").unwrap();
        save_choice(&path, "gpt-a", Some("high")).unwrap();
        let config: Config = parse(&path).unwrap();
        assert_eq!(config.model.as_deref(), Some("gpt-a"));
        assert_eq!(config.effort.as_deref(), Some("high"));
        assert_eq!(config.mouse, Some(true));
        save_choice(&path, "gpt-b", None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let config: Config = parse(&path).unwrap();
        assert_eq!(config.model.as_deref(), Some("gpt-b"));
        assert_eq!(config.effort, None);
        assert!(text.starts_with("# ours"), "{text}");
        assert!(
            text.find("model").unwrap() < text.find("[rules]").unwrap(),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn commands_get_the_whole_environment_unless_the_config_narrows_it() {
        use manifatura::tools::Inherit;
        let none: Config = toml::from_str("").unwrap();
        assert_eq!(none.commands.env.inherit, Inherit::All);
        assert!(none.commands.env.exclude.is_empty());
        let set: Config = toml::from_str(
            "[commands.env]\ninherit = \"core\"\npass = [\"UV_INDEX_*\"]\nexclude = [\"*_API_KEY\"]\n",
        )
        .unwrap();
        assert_eq!(set.commands.env.inherit, Inherit::Core);
        assert_eq!(set.commands.env.pass, ["UV_INDEX_*"]);
        assert_eq!(set.commands.env.exclude, ["*_API_KEY"]);
        assert!(toml::from_str::<Config>("[commands.env]\ninherit = \"some\"\n").is_err());
        assert!(toml::from_str::<Config>("[commands.env]\nbogus = 1\n").is_err());
    }

    #[test]
    fn old_files_fold_into_the_config() {
        let dir = scratch("fold");
        let config = dir.join("config.toml");
        std::fs::write(&config, "model = \"m\"\n").unwrap();
        let rules = dir.join("rules.toml");
        std::fs::write(&rules, "allow = [\"mcp__exa__*\"]\n").unwrap();
        let mcp = dir.join("mcp.toml");
        std::fs::write(
            &mcp,
            "[servers.exa]\nurl = \"https://mcp.exa.ai/mcp\"\neager = true\n",
        )
        .unwrap();
        assert!(fold(&rules, &config, "rules", None).unwrap().is_some());
        assert!(
            fold(&mcp, &config, "mcp", Some("servers"))
                .unwrap()
                .is_some()
        );
        let parsed: Config = parse(&config).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("m"));
        assert_eq!(parsed.rules.allow, ["mcp__exa__*"]);
        assert!(
            parsed.mcp.contains_key("exa"),
            "{}",
            std::fs::read_to_string(&config).unwrap()
        );
        assert!(!rules.exists() && dir.join("rules.toml.bak").exists());
        // Nothing left to move; and a table already there is not overwritten.
        assert!(fold(&rules, &config, "rules", None).unwrap().is_none());
        std::fs::write(&rules, "deny = []\n").unwrap();
        let kept = fold(&rules, &config, "rules", None).unwrap().unwrap();
        assert!(kept.contains("no longer read") && rules.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_servers_are_added_turned_off_and_removed_keeping_the_file() {
        let dir = std::env::temp_dir().join(format!("rho-mcp-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &path,
            "# ours\nmodel = \"gpt-a\"\n\n[rules]\nallow = [\"read\"]\n",
        )
        .unwrap();
        let exa = NewServer {
            url: Some("https://mcp.exa.ai/mcp".into()),
            redirect_path: Some("/oauth/return".into()),
            env_headers: BTreeMap::from([("x-api-key".into(), "EXA_API_KEY".into())]),
            eager: true,
            ..NewServer::default()
        };
        assert!(add_mcp(&path, "exa", &exa, false).unwrap());
        let fs = NewServer {
            command: vec!["npx".into(), "-y".into(), "server-fs".into()],
            env: BTreeMap::from([("ROOT".into(), ".".into())]),
            ..NewServer::default()
        };
        assert!(add_mcp(&path, "fs", &fs, false).unwrap());
        assert!(
            !add_mcp(&path, "fs", &exa, false).unwrap(),
            "kept without replace"
        );
        let config: Config = parse(&path).unwrap();
        assert_eq!(
            config.mcp["exa"].config.url.as_deref(),
            Some("https://mcp.exa.ai/mcp")
        );
        assert_eq!(
            config.mcp["exa"].config.env_headers["x-api-key"],
            "EXA_API_KEY"
        );
        assert!(config.mcp["exa"].config.eager);
        assert_eq!(
            config.mcp["exa"].config.oauth.redirect_path.as_deref(),
            Some("/oauth/return")
        );
        assert_eq!(config.mcp["fs"].config.command.as_deref(), Some("npx"));
        assert_eq!(config.mcp["fs"].config.args, ["-y", "server-fs"]);
        assert_eq!(config.mcp["fs"].config.env["ROOT"], ".");

        assert!(set_mcp_disabled(&path, "fs", true).unwrap());
        assert!(
            parse::<Config>(&path).unwrap().mcp["fs"]
                .availability
                .global_disabled
        );
        // A program runs sandboxed unless it says otherwise; rho's keys stay out of ServerConfig.
        let fs = &parse::<Config>(&path).unwrap().mcp["fs"];
        assert_eq!(fs.jail, crate::mcp::Jail::default());
        assert!(fs.config.command.is_some());
        assert!(set_mcp_disabled(&path, "fs", false).unwrap());
        assert!(
            !parse::<Config>(&path).unwrap().mcp["fs"]
                .availability
                .global_disabled
        );
        // `disabled` is rho's; anything else unknown is still refused, as manifatura's config refuses it.
        assert!(toml::from_str::<Config>("[mcp.x]\nurl = \"https://x\"\nbogus = 1\n").is_err());
        assert!(
            toml::from_str::<Config>("[mcp.x]\nurl = \"https://x\"\ndisabled = \"yes\"\n").is_err()
        );
        assert!(!set_mcp_disabled(&path, "nope", true).unwrap());

        assert!(remove_mcp(&path, "exa").unwrap());
        assert!(!remove_mcp(&path, "exa").unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("# ours\nmodel = \"gpt-a\"\n\n[rules]"),
            "{text}"
        );
        assert!(text.contains("[mcp.fs]"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
