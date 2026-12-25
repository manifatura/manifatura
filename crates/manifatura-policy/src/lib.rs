//! Approval policy for manifatura: rules that allow, ask about or deny actions, a tool call or
//! anything an app asks to authorize, by name and by the resources an action acts on: the
//! commands a shell line runs, the path a tool edits, the host a fetch connects to.
//!
//! ```no_run
//! use manifatura_actions::{Actions, Approvals, MemoryJournal};
//! use manifatura_policy::{Effect, Policy, Resources, Rules};
//!
//! let rules: Rules = serde_json::from_str(r#"{
//!     "allow": ["exec_command(git commit)", "web_fetch(*.rust-lang.org)", "mcp__exa__*"],
//!     "deny": ["exec_command(git push --force)"],
//!     "agents": { "reviewer": { "deny": ["mcp__exa__*"] } }
//! }"#).unwrap();
//! let approvals = Approvals::new();
//! let policy = Policy::new()
//!     .rules("config.toml", &rules).unwrap()
//!     .resources("web_fetch", Resources::host("url"))
//!     .default_for("read", Effect::Allow)
//!     .default(Effect::Ask);
//! let runtime = manifatura_core::Runtime::builder()
//!     .runner(Actions::new().journal(MemoryJournal::new()))
//!     .hooks(policy.hooks(&approvals))
//!     .build();
//! ```
//!
//! An [`Action`] has a name (a tool's, or one the app gives it), sometimes another name rules
//! may use ([`Action::alias`], `mcp__<server>__<tool>` for a tool from an MCP server), and an
//! input. A rule names an action, `web_fetch`, or an action and a pattern for its resources,
//! `web_fetch(docs.rs)`, read and matched as [`Policy::resources`] says for that action:
//! [`Resources::shell`] for `exec_command` unless set otherwise.
//!
//! Rules come from any number of sources (config files, say), each [`Entry`] keeping where it
//! came from. A rule applies to every agent, or only to the agent it names: the hooks read the
//! agent from the session ([`HookCx::agent_name`](manifatura_core::HookCx::agent_name)).
//!
//! How an action is decided, over the rules from every source that apply to its agent:
//!
//! 1. Rules and guards: a `deny` rule for the action, or for any of its resources, denies it;
//!    otherwise a [`Policy::guard`] that picks it asks, offering no grant; otherwise an `ask`
//!    rule asks. An `allow` rule for the action allows it; one for resources allows it when
//!    every resource is allowed by a rule and all of them could be read. So a `deny` in one
//!    source beats an `allow` in another, and no rule carves an exception out of a `deny`.
//! 2. Otherwise the defaults, in the order given: [`Policy::when`] and
//!    [`Policy::default_for`]; then [`Policy::default`] (ask, unless set).
//!
//! Every action [`Actions`](manifatura_actions::Actions) asks about ([`Authorize`]), a tool
//! call or what a tool finds while it runs, is decided by [`Policy::hooks`]. Asking goes
//! through [`Approvals`]: the
//! request offers grants, the rules that would allow the action next time
//! (`exec_command(git commit)`, never `rm` or `bash`; `web_fetch(docs.rs)`), which
//! [`Answer::AllowAndRemember`] adds to the policy and hands to [`Policy::on_grant`] for the
//! app to save. [`Answer::AllowAlways`] allows the same action again for the rest of the
//! session: the same input for an action with resources, the action otherwise. Rules are not a
//! security boundary: a sandbox is.
//!
//! Each decision, with the rules or the guard behind it, is a [`Decided`] hook event: observe
//! it to explain, trace or keep what ran unasked ([`Policy::record_decisions`]).

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod decided;
mod resources;
pub mod shell;

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

pub use decided::Decided;
pub use manifatura_actions::Action;
use manifatura_actions::{
    Answer, Approvals, Authorization, Authorize, Question, Request, approval_key, name_matches,
    record,
};
use manifatura_core::{HookCx, Hooks, SessionId, Tool, hook};
pub use resources::Resources;
use serde::{Deserialize, Serialize};

/// What to do with an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Let it happen.
    Allow,
    /// Ask someone first.
    Ask,
    /// Refuse it.
    Deny,
}

impl std::fmt::Display for Effect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Effect::Allow => "allow",
            Effect::Ask => "ask",
            Effect::Deny => "deny",
        })
    }
}

/// One rule: an action's name (`*` matches any run of characters, as in `mcp__github__*`) and,
/// optionally, a pattern for its resources, matched as the action's [`Resources`] say.
/// Written `web_fetch` or `exec_command(git commit)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Rule {
    /// The action, or a pattern of action names.
    pub action: String,
    /// A pattern for the action's resources; `None` for the whole action.
    pub resource: Option<String>,
}

impl Rule {
    /// A rule for the actions `action` names, whatever they act on.
    pub fn action(action: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            resource: None,
        }
    }

    /// A rule for the actions `action` names, on resources `pattern` matches.
    pub fn resource(action: impl Into<String>, pattern: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            resource: Some(pattern.into()),
        }
    }

    /// Reads `action` or `action(pattern)`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let Some(open) = text.find('(') else {
            if text.is_empty() || text.contains(char::is_whitespace) {
                return Err(format!(
                    "`{text}` is not a rule: write `action` or `action(pattern)`"
                ));
            }
            return Ok(Rule::action(text));
        };
        let (action, rest) = text.split_at(open);
        let Some(inner) = rest[1..].strip_suffix(')') else {
            return Err(format!("`{text}`: the pattern must end with `)`"));
        };
        let (action, inner) = (action.trim(), inner.trim());
        if action.is_empty() || action.contains(char::is_whitespace) || inner.is_empty() {
            return Err(format!("`{text}` names no action or no pattern"));
        }
        Ok(Rule::resource(action, inner))
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.resource {
            Some(pattern) => write!(f, "{}({pattern})", self.action),
            None => f.write_str(&self.action),
        }
    }
}

impl std::str::FromStr for Rule {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Rule::parse(s)
    }
}

/// A rule as the policy holds it: what it matches, its effect, for which agent and from where.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Entry {
    /// What it matches.
    pub rule: Rule,
    /// What it decides.
    pub effect: Effect,
    /// The agent it applies to; `None` for every agent.
    pub agent: Option<String>,
    /// Where it came from, such as a config file; `None` for rules added in code.
    pub source: Option<String>,
}

impl Entry {
    /// A rule for every agent, added in code.
    pub fn new(rule: Rule, effect: Effect) -> Self {
        Self {
            rule,
            effect,
            agent: None,
            source: None,
        }
    }

    /// Only for the agent named `agent`.
    pub fn agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    /// From `source`.
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    fn applies_to(&self, agent: Option<&str>) -> bool {
        match &self.agent {
            None => true,
            Some(a) => agent == Some(a.as_str()),
        }
    }
}

/// `rule`, then ` for agent` and ` in source` where they are set.
impl std::fmt::Display for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}`", self.rule)?;
        if let Some(agent) = &self.agent {
            write!(f, " for {agent}")?;
        }
        if let Some(source) = &self.source {
            write!(f, " in {source}")?;
        }
        Ok(())
    }
}

/// One agent's rules in a config file: the same three lists as [`Rules`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentRules {
    /// Rules that allow.
    pub allow: Vec<String>,
    /// Rules that ask.
    pub ask: Vec<String>,
    /// Rules that deny.
    pub deny: Vec<String>,
}

impl AgentRules {
    fn lists(&self) -> [(&Vec<String>, Effect); 3] {
        [
            (&self.allow, Effect::Allow),
            (&self.ask, Effect::Ask),
            (&self.deny, Effect::Deny),
        ]
    }

    fn is_empty(&self) -> bool {
        self.lists().iter().all(|(l, _)| l.is_empty())
    }
}

/// Rules as a config file holds them: lists of rule texts by what they decide, and the same
/// lists for single agents.
///
/// ```toml
/// allow = ["exec_command(git commit)", "mcp__exa__*"]
/// ask = ["mcp__github__*"]
/// deny = ["exec_command(git push --force)"]
///
/// [agents.reviewer]
/// deny = ["mcp__github__*"]
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    /// Rules that allow.
    pub allow: Vec<String>,
    /// Rules that ask.
    pub ask: Vec<String>,
    /// Rules that deny.
    pub deny: Vec<String>,
    /// Rules for single agents, by agent name.
    pub agents: BTreeMap<String, AgentRules>,
}

impl Rules {
    fn base(&self) -> AgentRules {
        AgentRules {
            allow: self.allow.clone(),
            ask: self.ask.clone(),
            deny: self.deny.clone(),
        }
    }

    /// Whether there are no rules at all.
    pub fn is_empty(&self) -> bool {
        self.base().is_empty() && self.agents.values().all(AgentRules::is_empty)
    }

    /// Only the rules that restrict (`ask`, `deny`), for a source that may not allow.
    pub fn restrictions(&self) -> Rules {
        Rules {
            ask: self.ask.clone(),
            deny: self.deny.clone(),
            agents: self
                .agents
                .iter()
                .map(|(name, a)| {
                    let kept = AgentRules {
                        ask: a.ask.clone(),
                        deny: a.deny.clone(),
                        ..AgentRules::default()
                    };
                    (name.clone(), kept)
                })
                .filter(|(_, a)| !a.is_empty())
                .collect(),
            ..Rules::default()
        }
    }

    /// The `allow` rules, with `agent: ` before one agent's: what
    /// [`restrictions`](Self::restrictions) leaves out.
    pub fn allows(&self) -> Vec<String> {
        let mut out: Vec<String> = self.allow.clone();
        for (name, rules) in &self.agents {
            out.extend(rules.allow.iter().map(|text| format!("{name}: {text}")));
        }
        out
    }

    /// The rules as entries from `source`.
    pub fn entries(&self, source: &str) -> Result<Vec<Entry>, String> {
        let mut out = Vec::new();
        let mut add = |agent: Option<&str>, rules: &AgentRules| -> Result<(), String> {
            for (list, effect) in rules.lists() {
                for text in list {
                    let mut entry = Entry::new(Rule::parse(text)?, effect).source(source);
                    if let Some(a) = agent {
                        entry = entry.agent(a);
                    }
                    out.push(entry);
                }
            }
            Ok(())
        };
        add(None, &self.base())?;
        for (name, rules) in &self.agents {
            add(Some(name), rules)?;
        }
        Ok(out)
    }
}

/// What [`Policy::decide`] concluded.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Verdict {
    /// The effect.
    pub effect: Effect,
    /// The rule that decided, if one did.
    pub rule: Option<Entry>,
    /// For an action that asks: the grants, rules that would allow it next time, when it is
    /// safe to offer them.
    pub grants: Vec<Rule>,
    /// The guard that asks, if one does ([`Policy::guard`]).
    pub guard: Option<String>,
    /// For an action with resources, each one that was read, with the rule for it: a `deny`
    /// before an `ask` before an `allow`. `None` when no rule names it. A rule for the whole
    /// action is in [`rule`](Self::rule), and a guard asks whatever the rules here say.
    pub resources: Vec<(String, Option<Entry>)>,
}

/// Where an action happens: the session, and the agent acting.
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
    /// The session.
    pub session: &'a SessionId,
    /// The agent's name, for rules that name one.
    pub agent: Option<&'a str>,
}

impl<'a> Context<'a> {
    /// An action in `session`, by no particular agent.
    pub fn new(session: &'a SessionId) -> Self {
        Self {
            session,
            agent: None,
        }
    }

    /// By the agent named `agent`.
    pub fn agent(mut self, agent: &'a str) -> Self {
        self.agent = Some(agent);
        self
    }
}

/// Picks actions, as [`Policy::when`] and [`Policy::limit`] do.
type When = Arc<dyn Fn(&Action, Context<'_>) -> bool + Send + Sync>;
type OnGrant = Arc<dyn Fn(&Rule, Option<&str>) + Send + Sync>;
type Alias = Arc<dyn Fn(&Tool) -> Option<String> + Send + Sync>;
type Tree = Arc<dyn Fn(&HookCx) -> String + Send + Sync>;

/// Rules and defaults deciding which actions happen, which ask and which are refused. Cheap to
/// clone; clones share their rules, so a grant kept in one session holds in all.
#[derive(Clone)]
pub struct Policy(Arc<RwLock<Inner>>);

struct Inner {
    entries: Vec<Entry>,
    /// Each with its name, if it was given one, for listing.
    defaults: Vec<(Option<String>, When, Effect)>,
    /// Actions that ask whatever the rules allow, by name.
    guards: Vec<(String, When)>,
    default: Effect,
    /// How to read and match resources, by action pattern; the first that matches counts.
    resources: Vec<(String, Resources)>,
    /// Sources whose rules do not allow actions `when` picks.
    limits: Vec<(String, When)>,
    /// Where grants may be kept, and the source each place's rules load as.
    places: Vec<(String, String)>,
    /// Which actions that ask may offer a grant for the whole action.
    grant_whole: Option<When>,
    on_grant: Option<OnGrant>,
    /// Another name rules may use for a tool.
    alias: Alias,
    /// The tree of sessions a session's "always" answers hold in.
    session_tree: Option<Tree>,
    /// "Always" answers, by session tree and scope.
    always: Arc<Mutex<HashSet<(String, String)>>>,
}

impl Inner {
    /// Whether `entry` applies to `action` in `cx`: its agent, its action, and no limit on its
    /// source that keeps it from allowing this action.
    fn applies(&self, entry: &Entry, action: &Action, cx: Context<'_>) -> bool {
        entry.applies_to(cx.agent)
            && name_matches(&entry.rule.action, &action.name, action.alias.as_deref())
            && !(entry.effect == Effect::Allow && self.limited(entry.source.as_deref(), action, cx))
    }

    /// Whether a limit keeps `source`'s rules from allowing `action`.
    fn limited(&self, source: Option<&str>, action: &Action, cx: Context<'_>) -> bool {
        self.limits
            .iter()
            .any(|(limited, when)| source == Some(limited.as_str()) && when(action, cx))
    }

    /// How `action`'s resources are read, if they are.
    fn resources_for(&self, action: &Action) -> Option<&Resources> {
        self.resources
            .iter()
            .find(|(pattern, _)| name_matches(pattern, &action.name, action.alias.as_deref()))
            .map(|(_, r)| r)
    }
}

impl std::fmt::Debug for Policy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.0.read().unwrap();
        let resources: Vec<&str> = inner.resources.iter().map(|(a, _)| a.as_str()).collect();
        f.debug_struct("Policy")
            .field("entries", &inner.entries)
            .field("defaults", &inner.defaults.len())
            .field("default", &inner.default)
            .field("resources", &resources)
            .finish_non_exhaustive()
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self::new()
    }
}

impl Policy {
    /// No rules; every action asks. `exec_command`'s resources are the commands of its `cmd`
    /// ([`Resources::shell`]), and a tool from an MCP server goes by `mcp__<server>__<tool>`
    /// too ([`manifatura_actions::tool_alias`]).
    pub fn new() -> Self {
        Self(Arc::new(RwLock::new(Inner {
            entries: Vec::new(),
            defaults: Vec::new(),
            guards: Vec::new(),
            default: Effect::Ask,
            resources: vec![("exec_command".into(), Resources::shell("cmd"))],
            limits: Vec::new(),
            places: Vec::new(),
            grant_whole: None,
            on_grant: None,
            alias: Arc::new(manifatura_actions::tool_alias),
            session_tree: None,
            always: Arc::default(),
        })))
    }

    fn edit(self, f: impl FnOnce(&mut Inner)) -> Self {
        f(&mut self.0.write().unwrap());
        self
    }

    /// Allows the actions called `names`, as whole actions.
    pub fn allow<S: Into<String>>(self, names: impl IntoIterator<Item = S>) -> Self {
        self.named(names, Effect::Allow)
    }

    /// Asks about the actions called `names`.
    pub fn ask<S: Into<String>>(self, names: impl IntoIterator<Item = S>) -> Self {
        self.named(names, Effect::Ask)
    }

    /// Refuses the actions called `names`.
    pub fn deny<S: Into<String>>(self, names: impl IntoIterator<Item = S>) -> Self {
        self.named(names, Effect::Deny)
    }

    fn named<S: Into<String>>(self, names: impl IntoIterator<Item = S>, effect: Effect) -> Self {
        names
            .into_iter()
            .fold(self, |p, name| p.rule(Rule::action(name), effect))
    }

    /// Adds a rule for every agent.
    pub fn rule(self, rule: Rule, effect: Effect) -> Self {
        self.entry(Entry::new(rule, effect))
    }

    /// Adds an entry.
    pub fn entry(self, entry: Entry) -> Self {
        self.edit(|i| i.entries.push(entry))
    }

    /// Adds the rules of a config file, keeping `source` as where they came from.
    pub fn rules(self, source: impl Into<String>, rules: &Rules) -> Result<Self, String> {
        let entries = rules.entries(&source.into())?;
        Ok(self.edit(|i| i.entries.extend(entries)))
    }

    /// Reads the resources of the actions `action` names (a name or pattern, matched as rules
    /// are) with `resources`, for rules like `action(pattern)`. Given again for the same
    /// `action`, it replaces the first; otherwise the first given that matches counts.
    pub fn resources(self, action: impl Into<String>, resources: Resources) -> Self {
        let action = action.into();
        self.edit(
            |i| match i.resources.iter_mut().find(|(a, _)| *a == action) {
                Some(slot) => slot.1 = resources,
                None => i.resources.push((action, resources)),
            },
        )
    }

    /// The actions, by name or pattern, whose resources the policy reads.
    pub fn resource_actions(&self) -> Vec<String> {
        let inner = self.0.read().unwrap();
        inner.resources.iter().map(|(a, _)| a.clone()).collect()
    }

    /// Decides actions no rule decides for which `when` is true; checked in the order added,
    /// with [`default_for`](Self::default_for), before the [`default`](Self::default).
    pub fn when(
        self,
        when: impl Fn(&Action, Context<'_>) -> bool + Send + Sync + 'static,
        effect: Effect,
    ) -> Self {
        self.edit(|i| i.defaults.push((None, Arc::new(when), effect)))
    }

    /// As [`when`](Self::when), named `name` in [`defaults`](Self::defaults).
    pub fn when_named(
        self,
        name: impl Into<String>,
        when: impl Fn(&Action, Context<'_>) -> bool + Send + Sync + 'static,
        effect: Effect,
    ) -> Self {
        let name = name.into();
        self.edit(|i| i.defaults.push((Some(name), Arc::new(when), effect)))
    }

    /// Decides the actions `action` names (a name or pattern, matched as rules are) that no
    /// rule decides; named by `action` in [`defaults`](Self::defaults).
    pub fn default_for(self, action: impl Into<String>, effect: Effect) -> Self {
        let action = action.into();
        let name = action.clone();
        self.when_named(
            name,
            move |a, _| name_matches(&action, &a.name, a.alias.as_deref()),
            effect,
        )
    }

    /// The named defaults, in the order they are checked, then the overall default as
    /// `None`.
    pub fn defaults(&self) -> Vec<(Option<String>, Effect)> {
        let inner = self.0.read().unwrap();
        let mut out: Vec<_> = inner
            .defaults
            .iter()
            .filter_map(|(name, _, e)| name.clone().map(|n| (Some(n), *e)))
            .collect();
        out.push((None, inner.default));
        out
    }

    /// Asks about every action for which `when` is true, whatever the rules allow: only a
    /// `deny` rule decides before it, so no `allow` rule or default lets such an action happen
    /// unasked, and the question offers no grant. For actions too dangerous to allow by rule,
    /// such as deleting a tree of files; `name` is the question's reason. An "always" answer
    /// still holds for the same action in the session, as for any question.
    pub fn guard(
        self,
        name: impl Into<String>,
        when: impl Fn(&Action, Context<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        let name = name.into();
        self.edit(|i| i.guards.push((name, Arc::new(when))))
    }

    /// The guards' names, in the order added.
    pub fn guards(&self) -> Vec<String> {
        let inner = self.0.read().unwrap();
        inner.guards.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Decides what nothing else decides (default: ask).
    pub fn default(self, effect: Effect) -> Self {
        self.edit(|i| i.default = effect)
    }

    /// Gives the other name rules may use for a tool, in place of
    /// [`manifatura_actions::tool_alias`]. The hooks ([`hooks`](Self::hooks),
    /// [`hide_denied`](Self::hide_denied)) both use it.
    pub fn tool_alias(
        self,
        alias: impl Fn(&Tool) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.edit(|i| i.alias = Arc::new(alias))
    }

    /// Keeps the `allow` rules from `source` from applying to actions for which `when` is
    /// true; its `ask` and `deny` rules still do. For a source that may allow some things but
    /// not others, such as a project's rules and commands leaving the sandbox.
    pub fn limit(
        self,
        source: impl Into<String>,
        when: impl Fn(&Action, Context<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        let source = source.into();
        self.edit(|i| i.limits.push((source, Arc::new(when))))
    }

    /// Offers `place` for keeping grants in each question that offers them
    /// ([`Request::places`]), in the order places are added; the first is where
    /// [`Answer::AllowAndRemember`] keeps them. A grant kept there joins the policy as `source`
    /// at once, and a question leaves the place out when a [`limit`](Self::limit) keeps
    /// `source` from allowing the action, since a grant kept there could never allow it.
    pub fn grant_in(self, place: impl Into<String>, source: impl Into<String>) -> Self {
        let (place, source) = (place.into(), source.into());
        self.edit(|i| i.places.push((place, source)))
    }

    /// The places a question about `action` offers: those whose rules could allow it.
    fn offered_places(&self, action: &Action, cx: Context<'_>) -> Vec<String> {
        let inner = self.0.read().unwrap();
        inner
            .places
            .iter()
            .filter(|(_, source)| !inner.limited(Some(source), action, cx))
            .map(|(place, _)| place.clone())
            .collect()
    }

    /// Lets an action without resources, which asks with no rule deciding it, offer a grant
    /// for the whole action, by its alias where it has one (`mcp__server__tool`), when `when`
    /// is true. Actions with resources offer grants for them whatever this says.
    pub fn grant_whole(
        self,
        when: impl Fn(&Action, Context<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.edit(|i| i.grant_whole = Some(Arc::new(when)))
    }

    /// Called with each grant an [`Answer::AllowAndRemember`] or
    /// [`Answer::AllowAndRememberIn`] adds, and the place chosen, if places were offered, for
    /// the app to save.
    pub fn on_grant(self, f: impl Fn(&Rule, Option<&str>) + Send + Sync + 'static) -> Self {
        self.edit(|i| i.on_grant = Some(Arc::new(f)))
    }

    /// The tree of sessions a session belongs to, named by `f`: an "always" answer in one holds
    /// in every session of its tree while the policy lives, such as a session and its
    /// children: `.session_tree(|cx| cx.root().to_string())` ([`HookCx::root`]). Default: each
    /// session on its own. Answers are also kept in the session that gave them.
    pub fn session_tree(self, f: impl Fn(&HookCx) -> String + Send + Sync + 'static) -> Self {
        self.edit(|i| i.session_tree = Some(Arc::new(f)))
    }

    /// Removes the rules that came from `source`, as when it is no longer trusted.
    pub fn remove_source(&self, source: &str) {
        self.0
            .write()
            .unwrap()
            .entries
            .retain(|e| e.source.as_deref() != Some(source));
    }

    /// Replaces the rules that came from `source` with `rules`, at once: no action is decided
    /// with neither set in place. On an error in `rules`, the old ones stay.
    pub fn replace_source(&self, source: &str, rules: &Rules) -> Result<(), String> {
        let entries = rules.entries(source)?;
        let mut inner = self.0.write().unwrap();
        inner
            .entries
            .retain(|e| e.source.as_deref() != Some(source));
        inner.entries.extend(entries);
        Ok(())
    }

    /// Adds a rule for every agent to a policy in use.
    pub fn add_rule(&self, rule: Rule, effect: Effect) {
        self.add_entry(Entry::new(rule, effect));
    }

    /// Adds an entry to a policy in use.
    pub fn add_entry(&self, entry: Entry) {
        self.0.write().unwrap().entries.push(entry);
    }

    /// The rules, in the order added.
    pub fn list(&self) -> Vec<Entry> {
        self.0.read().unwrap().entries.clone()
    }

    /// Whether a `deny` rule for `cx`'s agent refuses `action` whatever its input: a rule for
    /// the whole action, not one for resources. For hiding tools that could never run.
    pub fn denies_tool(&self, action: &Action, cx: Context<'_>) -> bool {
        let inner = self.0.read().unwrap();
        inner.entries.iter().any(|e| {
            e.effect == Effect::Deny && e.rule.resource.is_none() && inner.applies(e, action, cx)
        })
    }

    /// Decides `action`, taken in `cx`.
    pub fn decide(&self, action: &Action, cx: Context<'_>) -> Verdict {
        let inner = self.0.read().unwrap();
        let rules: Vec<&Entry> = inner
            .entries
            .iter()
            .filter(|e| inner.applies(e, action, cx))
            .collect();
        let resources = inner.resources_for(action);
        let (found, whole) = match resources {
            Some(r) => r.read(action),
            None => (Vec::new(), false),
        };
        // Whether the rule's pattern matches `resource`.
        let matches = |e: &Entry, resource: &str| match (&e.rule.resource, resources) {
            (Some(pattern), Some(r)) => r.matches(pattern, resource),
            _ => false,
        };
        let ruled: Vec<(String, Option<Entry>)> = found
            .iter()
            .map(|resource| {
                let rule = [Effect::Deny, Effect::Ask, Effect::Allow]
                    .into_iter()
                    .find_map(|effect| {
                        rules
                            .iter()
                            .find(|e| e.effect == effect && matches(e, resource))
                    });
                (resource.clone(), rule.map(|e| (*e).clone()))
            })
            .collect();
        let verdict = |effect, rule| Verdict {
            effect,
            rule,
            grants: Vec::new(),
            guard: None,
            resources: ruled.clone(),
        };
        // The rule of `effect` for the whole action, or for any of its resources.
        let rule_for = |effect: Effect| -> Option<Entry> {
            let whole = rules
                .iter()
                .find(|e| e.effect == effect && e.rule.resource.is_none());
            let any = || {
                rules
                    .iter()
                    .find(|e| e.effect == effect && found.iter().any(|r| matches(e, r)))
            };
            whole.or_else(any).map(|e| (*e).clone())
        };

        if let Some(r) = rule_for(Effect::Deny) {
            return verdict(Effect::Deny, Some(r));
        }
        if let Some((name, _)) = inner.guards.iter().find(|(_, when)| when(action, cx)) {
            return Verdict {
                guard: Some(name.clone()),
                ..verdict(Effect::Ask, None)
            };
        }
        if let Some(r) = rule_for(Effect::Ask) {
            return verdict(Effect::Ask, Some(r));
        }
        if let Some(r) = rules
            .iter()
            .find(|e| e.effect == Effect::Allow && e.rule.resource.is_none())
        {
            return verdict(Effect::Allow, Some((*r).clone()));
        }
        let mut grants = Vec::new();
        if let Some(r) = resources {
            let mut unallowed = Vec::new();
            let mut deciding = None;
            for resource in &found {
                match rules
                    .iter()
                    .find(|e| e.effect == Effect::Allow && matches(e, resource))
                {
                    Some(e) => deciding = Some((*e).clone()),
                    None => unallowed.push(resource.as_str()),
                }
            }
            if whole && unallowed.is_empty() && !found.is_empty() {
                return verdict(Effect::Allow, deciding);
            }
            if whole {
                grants = offered_grants(action, r, &unallowed);
            }
        }
        let effect = inner
            .defaults
            .iter()
            .find(|(_, when, _)| when(action, cx))
            .map_or(inner.default, |(_, _, e)| *e);
        if effect == Effect::Ask
            && resources.is_none()
            && inner
                .grant_whole
                .as_ref()
                .is_some_and(|when| when(action, cx))
        {
            grants.push(Rule::action(
                action.alias.as_deref().unwrap_or(&action.name),
            ));
        }
        Verdict {
            grants: if effect == Effect::Ask {
                grants
            } else {
                Vec::new()
            },
            ..verdict(effect, None)
        }
    }

    /// The other name rules may use for `tool`, as [`tool_alias`](Self::tool_alias) gives it.
    fn alias_of(&self, tool: &Tool) -> Option<String> {
        let alias = self.0.read().unwrap().alias.clone();
        alias(tool)
    }

    /// A `Step` hook that leaves out of each model call the tools a `deny` rule refuses as a
    /// whole for the session's agent ([`denies_tool`](Self::denies_tool)), deferred ones
    /// included, so the model is never offered a tool that cannot run. A rule with a resource
    /// pattern hides nothing. It is worked out again at every step, so a rule added or removed
    /// mid-session takes effect at the next call. Register it after the hooks that add tools.
    /// `manifatura_kit::catalog` indexes the deferred tools the `Step` hooks leave, so hidden
    /// tools cannot be found either. Calls are still checked by [`hooks`](Self::hooks): hiding
    /// is not the guarantee.
    pub fn hide_denied(&self) -> Hooks {
        let policy = self.clone();
        Hooks::new().on(move |mut step: hook::Step, cx| {
            step.tools.retain(|tool| {
                let mut action = Action::new(tool.name(), serde_json::Value::Null);
                if let Some(alias) = policy.alias_of(tool) {
                    action = action.alias(alias);
                }
                let context = Context::new(cx.session_id()).agent(cx.agent_name());
                !policy.denies_tool(&action, context)
            });
            async move { step }
        })
    }

    /// The hooks applying the policy to every [`Action`] the session's
    /// [`Actions`](manifatura_actions::Actions) asks about ([`Authorize`]): each tool call as it
    /// will run, named by its tool with the tool's alias, and whatever a tool finds while it
    /// runs ([`authorize`](manifatura_actions::authorize)), such as `web_fetch`'s redirects.
    /// Allowed actions happen, denied ones are refused with the rule that refused them, and
    /// the rest ask through `approvals`. Rules for one agent apply in sessions of an agent with
    /// that name. The request's reason is the guard or rule that asks, or the input's
    /// `justification` field when it has one (as an `exec_command` asking to leave the
    /// sandbox does). Each decision is a [`Decided`] event. Answers are recorded in the session
    /// (custom `approval` records). They include [`manifatura_actions::required`].
    ///
    /// ```no_run
    /// # use manifatura_core::Runtime;
    /// use manifatura_actions::{Actions, Approvals, MemoryJournal};
    /// use manifatura_policy::{Policy, Resources};
    ///
    /// let approvals = Approvals::new();
    /// let policy = Policy::new().resources("web_fetch", Resources::host("url"));
    /// let runtime = Runtime::builder()
    ///     .runner(Actions::new().journal(MemoryJournal::new()))
    ///     .hooks(policy.hooks(&approvals))
    ///     .build();
    /// ```
    pub fn hooks(&self, approvals: &Approvals) -> Hooks {
        let (policy, approvals) = (self.clone(), approvals.clone());
        Hooks::new()
            .on(move |e: Authorize, cx| {
                let action = policy.action_of(e);
                let (policy, approvals) = (policy.clone(), approvals.clone());
                async move {
                    match policy.judge(action.clone(), &cx).await {
                        Ok(None) => Authorization::Allow,
                        Err(why) => Authorization::Deny(why),
                        Ok(Some(question)) => {
                            let answer = approvals.ask(question.request.clone()).await;
                            record(&cx, &action, &answer);
                            question.answered(&answer, &cx);
                            match answer {
                                Answer::Deny(why) => Authorization::Deny(why.unwrap_or_default()),
                                _ => Authorization::Allow,
                            }
                        }
                    }
                }
            })
            .and(manifatura_actions::required())
    }

    /// The policy as rules for [`Actions::authorize`](manifatura_actions::Actions::authorize):
    /// it says what it allows, refuses and asks, and `Actions` does the asking. The policy is
    /// `Into<Hooks>` with these.
    pub fn rules_hooks(&self) -> Hooks {
        let policy = self.clone();
        Hooks::new()
            .on(move |e: Authorize, cx| {
                let action = policy.action_of(e);
                let policy = policy.clone();
                async move {
                    match policy.judge(action, &cx).await {
                        Ok(None) => Authorization::Allow,
                        Ok(Some(question)) => Authorization::ask(question),
                        Err(why) => Authorization::Deny(why),
                    }
                }
            })
            .and(manifatura_actions::required())
    }

    /// What `e` asks about, as rules see it: a tool call by its tool's alias.
    fn action_of(&self, e: Authorize) -> Action {
        let mut action = e.action;
        if let Some(tool) = &e.tool {
            action.alias = self.alias_of(tool);
        }
        action
    }

    /// Decides `action`: `Ok(None)` when it may happen, a question whose answer it keeps when
    /// it asks, and the reason when it may not.
    async fn judge(&self, action: Action, cx: &HookCx) -> Result<Option<Question>, String> {
        let policy = self.clone();
        let tree = {
            let inner = policy.0.read().unwrap();
            match &inner.session_tree {
                Some(f) => f(cx),
                None => cx.session_id().as_str().to_owned(),
            }
        };
        let context = Context::new(cx.session_id()).agent(cx.agent_name());
        let v = policy.decide(&action, context);
        // "Always" covers the same input for an action with resources, or the whole action.
        let has_resources = policy.0.read().unwrap().resources_for(&action).is_some();
        let scope = match has_resources {
            true => format!("{} {}", action.name, action.input),
            false => action.name.clone(),
        };
        let key = approval_key(&scope);
        let always = policy.0.read().unwrap().always.clone();
        let covered = v.effect == Effect::Ask
            && (cx.state::<bool>(&key) == Some(true)
                || always
                    .lock()
                    .unwrap()
                    .contains(&(tree.clone(), key.clone())));
        cx.run(Decided {
            action: action.clone(),
            verdict: v.clone(),
            always: covered,
        })
        .await;
        let what = match (&action.summary, action.is_call()) {
            (_, true) => "this call".to_owned(),
            (Some(summary), false) => summary.clone(),
            (None, false) => format!("`{}`", action.name),
        };
        match v.effect {
            Effect::Allow => return Ok(None),
            Effect::Deny => {
                return Err(match &v.rule {
                    Some(r) => format!("the policy denies {what} (rule {r})"),
                    None => format!("the policy denies {what}"),
                });
            }
            Effect::Ask if covered => return Ok(None),
            Effect::Ask => {}
        }
        let mut request = Request::from_hook(cx, action.clone())
            .scope(scope)
            .agent(cx.agent_name());
        if let Some(guard) = &v.guard {
            request = request.reason(guard.clone());
        } else if let Some(j) = action.input["justification"].as_str() {
            request = request.reason(j);
        } else if let Some(r) = &v.rule {
            request = request.reason(format!("rule {r} asks"));
        }
        // With places to choose from, offer only those whose rules could allow this action,
        // and no grant when none could.
        let mut grants = v.grants;
        let has_places = !policy.0.read().unwrap().places.is_empty();
        let places = policy.offered_places(&action, context);
        if has_places && places.is_empty() {
            grants.clear();
        }
        if !grants.is_empty() {
            let texts: Vec<String> = grants.iter().map(Rule::to_string).collect();
            request = request.grants(texts).places(places.clone());
        }
        Ok(Some(Question::new(request).remember(move |answer, cx| {
            let hold_always = || {
                always.lock().unwrap().insert((tree.clone(), key.clone()));
                cx.set_state(key.clone(), true);
            };
            match answer {
                Answer::Deny(_) => {}
                Answer::AllowAndRemember | Answer::AllowAndRememberIn(_) if !grants.is_empty() => {
                    let place = match answer {
                        Answer::AllowAndRememberIn(place) => Some(place.clone()),
                        _ => places.first().cloned(),
                    };
                    // A place the question did not offer keeps nothing: the answer holds for the
                    // session, as "always" does.
                    if has_places && !place.as_ref().is_some_and(|p| places.contains(p)) {
                        hold_always();
                        return;
                    }
                    // The grant joins as its place's source, so that source's limits hold for it
                    // now too.
                    let (save, source) = {
                        let inner = policy.0.read().unwrap();
                        let source = place.as_ref().and_then(|p| {
                            inner
                                .places
                                .iter()
                                .find(|(name, _)| name == p)
                                .map(|(_, s)| s.clone())
                        });
                        (inner.on_grant.clone(), source)
                    };
                    for g in &grants {
                        let mut entry = Entry::new(g.clone(), Effect::Allow);
                        if let Some(source) = &source {
                            entry = entry.source(source.clone());
                        }
                        policy.add_entry(entry);
                        if let Some(save) = &save {
                            save(g, place.as_deref());
                        }
                    }
                }
                Answer::AllowAlways | Answer::AllowAndRemember | Answer::AllowAndRememberIn(_) => {
                    hold_always();
                }
                _ => {}
            }
        })))
    }
}

impl From<Policy> for Hooks {
    fn from(policy: Policy) -> Self {
        policy.rules_hooks()
    }
}

/// The grants that would allow `action` next time, given the resources no rule allows yet:
/// those the code asking proposes ([`Action::grants`]) when they cover every one, otherwise
/// one per resource from [`Resources::grant`], and none when any resource has no grant.
fn offered_grants(action: &Action, resources: &Resources, unallowed: &[&str]) -> Vec<Rule> {
    if unallowed.is_empty() {
        return Vec::new();
    }
    let proposed = &action.grants;
    let covered = |r: &&str| proposed.iter().any(|g| resources.matches(g, r));
    if !proposed.is_empty() && unallowed.iter().all(covered) {
        return proposed
            .iter()
            .map(|g| Rule::resource(action.name.clone(), g.clone()))
            .collect();
    }
    let mut grants: Vec<Rule> = Vec::new();
    for resource in unallowed {
        let Some(pattern) = resources.grant_for(resource) else {
            return Vec::new();
        };
        let rule = Rule::resource(action.name.clone(), pattern);
        if !grants.contains(&rule) {
            grants.push(rule);
        }
    }
    grants
}
