//! Agents written as Markdown files ([`Definition`]), and the helpers for building an agent
//! from another: [`keep_tools`] keeps only the tools some patterns name.

use manifatura_core::{Agent, Effort};
use serde::Deserialize;
use serde_json::Value;

/// Splits a Markdown file into its YAML frontmatter, between `---` lines at the top, and the
/// body after it. A byte-order mark is skipped. The error says what is wrong.
///
/// ```
/// let (yaml, body) = manifatura_kit::agents::split_frontmatter("---\nname: x\n---\nHello\n").unwrap();
/// assert_eq!((yaml, body), ("name: x", "Hello\n"));
/// ```
pub fn split_frontmatter(text: &str) -> Result<(&str, &str), &'static str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = text
        .strip_prefix("---")
        .filter(|r| r.starts_with('\n') || r.starts_with("\r\n"))
        .ok_or("no frontmatter")?;
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .unwrap_or(rest);
    let end = if rest.starts_with("---") {
        Some(0)
    } else {
        rest.find("\n---").map(|i| i + 1)
    };
    let Some(end) = end else {
        return Err("the frontmatter is not closed");
    };
    let yaml = rest[..end].trim_end_matches(['\n', '\r']);
    let body = rest[end + 3..].split_once('\n').map_or("", |(_, b)| b);
    Ok((yaml, body))
}

/// An agent written as Markdown: YAML frontmatter with a `name` and a `description`, and
/// optionally `tools` (patterns, as a list), `fork`, `agents_md`, `max_steps`,
/// `model`, `effort` and `rules`, then the body: the agent's instructions, or a fork's
/// brief. Any other key is an error, and so are `tools` or `agents_md` with `fork`.
///
/// It describes an agent built from another when it starts ([`agent`](Self::agent)), as the
/// [`task`](crate::task) tool does with
/// [`Subagent::from_definition`](crate::task::Subagent::from_definition).
///
/// ```
/// let def = manifatura_kit::agents::Definition::parse(
///     "---\nname: explore\ndescription: Answers one question about the code.\nrules:\n  deny: [\"mcp__github__*\"]\n---\nReport with path:line.\n",
/// )
/// .unwrap();
/// assert_eq!(def.name, "explore");
/// assert_eq!(def.rules.unwrap()["deny"][0], "mcp__github__*");
/// assert_eq!(def.body, "Report with path:line.\n");
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Definition {
    /// Lowercase letters, digits and single hyphens.
    pub name: String,
    /// What it is for.
    pub description: String,
    /// The most model calls the child makes.
    pub max_steps: Option<usize>,
    /// The only tools the child has, as patterns ([`tool_matches`](manifatura_actions::tool_matches)); `None` keeps all of its
    /// parent's. The others are left out of its agent, so it is never offered them.
    pub tools: Option<Vec<String>>,
    /// Whether the child runs its parent's own agent, prompt and tools, with the body as its
    /// brief, instead of an agent of its own.
    pub fork: bool,
    /// Whether the host includes its project instructions (such as `AGENTS.md`) in the
    /// child's own prompt; default `true`. Meaningless for a fork.
    pub agents_md: bool,
    /// Rules for the subagent, as written, for the host to read and apply (as with
    /// `manifatura-policy`'s agent rules); this crate does not read them.
    pub rules: Option<Value>,
    /// The model it runs on; `None` is its parent's.
    pub model: Option<String>,
    /// The effort it runs at; `None` is its parent's.
    pub effort: Option<Effort>,
    /// The Markdown after the frontmatter.
    pub body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frontmatter {
    name: Option<String>,
    #[serde(default)]
    description: String,
    max_steps: Option<usize>,
    tools: Option<Vec<String>>,
    #[serde(default)]
    fork: bool,
    agents_md: Option<bool>,
    rules: Option<Value>,
    model: Option<String>,
    effort: Option<String>,
}

impl Definition {
    /// Reads a definition; the error says what is wrong.
    pub fn parse(text: &str) -> Result<Definition, String> {
        let (yaml, body) = split_frontmatter(text)?;
        let front: Frontmatter = serde_norway::from_str(yaml)
            .map_err(|e| format!("could not read the frontmatter: {e}"))?;
        let name = front.name.ok_or("the frontmatter has no name")?;
        let valid = name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if name.is_empty() || !valid || name.starts_with('-') || name.ends_with('-') {
            return Err(format!(
                "the name {name:?} should be lowercase letters, digits and single hyphens"
            ));
        }
        if front.description.trim().is_empty() {
            return Err("the frontmatter has no description".into());
        }
        let effort = match front.effort.as_deref() {
            Some(text) => Some(Effort::parse(text).ok_or_else(|| {
                format!("the effort {text:?} should be off, low, medium, high, xhigh, max or ultra")
            })?),
            None => None,
        };
        if front.fork && front.tools.is_some() {
            return Err("a fork runs its parent's tools: leave out `tools` or `fork`".into());
        }
        if front.fork && front.agents_md.is_some() {
            return Err("a fork runs its parent's prompt: leave out `agents_md` or `fork`".into());
        }
        Ok(Definition {
            name,
            description: front.description.trim().to_string(),
            max_steps: front.max_steps,
            tools: front.tools,
            fork: front.fork,
            agents_md: front.agents_md.unwrap_or(true),
            rules: front.rules,
            model: front.model.filter(|m| !m.trim().is_empty()),
            effort,
            body: body.to_string(),
        })
    }
}

impl Definition {
    /// The agent this definition describes, built from `parent`. Without `fork`, its body is the
    /// instructions and it keeps only the tools `tools` names; a fork is `parent` itself, and
    /// its body is the brief, which [`Subagent::from_definition`](crate::task::Subagent::from_definition)
    /// sends. Either way, `model` and `effort` apply where given, and `max_steps` adds
    /// [`task::budget`](crate::task::budget). `rules` and `agents_md` are the host's to apply.
    pub fn agent(&self, parent: Agent) -> Agent {
        let mut agent = match self.fork {
            true => parent,
            false => keep_tools(parent, self.tools.as_deref()).with_instructions(self.body.clone()),
        };
        if let Some(model) = &self.model {
            agent = agent.model(model.clone());
        }
        if let Some(effort) = self.effort {
            agent = agent.reasoning(effort);
        }
        if let Some(n) = self.max_steps {
            agent = agent.hooks(crate::task::budget(n));
        }
        agent
    }
}

/// `agent` with only the tools some pattern names; all of them for `None`.
pub fn keep_tools(agent: Agent, patterns: Option<&[String]>) -> Agent {
    let Some(patterns) = patterns else {
        return agent;
    };
    let drop: Vec<String> = agent
        .tool_list()
        .iter()
        .filter(|t| {
            !patterns
                .iter()
                .any(|p| manifatura_actions::tool_matches(p, t))
        })
        .map(|t| t.name().to_owned())
        .collect();
    drop.iter().fold(agent, |a, name| a.without_tool(name))
}
