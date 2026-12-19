//! What an action acts on, as rules name it: the commands a shell line runs, the path a tool
//! edits, the host a fetch connects to.

use std::sync::Arc;

use manifatura_actions::Action;

use crate::shell;

type Read = Arc<dyn Fn(&Action) -> (Vec<String>, bool) + Send + Sync>;
type Matches = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
type Grant = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// How to read an action's resources, and how a rule's pattern matches one: the `git commit`
/// in `exec_command(git commit)`, the `*.rs` in `edit(*.rs)`, the `docs.rs` in
/// `web_fetch(docs.rs)`. Given to [`Policy::resources`](crate::Policy::resources) for the
/// actions it applies to.
///
/// An action may have several resources, as a shell line runs several commands: a rule that
/// denies or asks about any of them decides the action, and allow rules allow it only when
/// each is allowed. An action whose resources cannot all be read, such as a line with a
/// command substitution, is never allowed by its resources.
///
/// ```
/// use manifatura_policy::Resources;
///
/// // The table a query tool reads, matched exactly or by a `prefix_*` pattern, and offered
/// // as a grant as it is.
/// let tables = Resources::new(
///     |action| action.input["table"].as_str().map(|t| vec![t.to_owned()]),
///     |pattern, table| match pattern.strip_suffix('*') {
///         Some(prefix) => table.starts_with(prefix),
///         None => pattern == table,
///     },
/// )
/// .grant(|table| Some(table.to_owned()));
/// # let _ = tables;
/// ```
#[derive(Clone)]
pub struct Resources {
    read: Read,
    matches: Matches,
    grant: Option<Grant>,
}

impl std::fmt::Debug for Resources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resources")
            .field("grant", &self.grant.is_some())
            .finish_non_exhaustive()
    }
}

impl Resources {
    /// Resources read by `read`, `None` when it cannot tell, and matched by
    /// `matches(pattern, resource)`. Asking about such an action offers no grant unless
    /// [`grant`](Self::grant) says what one would be.
    pub fn new(
        read: impl Fn(&Action) -> Option<Vec<String>> + Send + Sync + 'static,
        matches: impl Fn(&str, &str) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            read: Arc::new(move |action| match read(action) {
                Some(resources) => (resources, true),
                None => (Vec::new(), false),
            }),
            matches: Arc::new(matches),
            grant: None,
        }
    }

    /// What a grant for `resource` would be, as a pattern: the rule an "allow and remember"
    /// keeps; `None` when none is safe to offer (as for `rm`, which a prefix rule would allow
    /// with any arguments). A grant is offered only when every resource not yet allowed has
    /// one.
    pub fn grant(mut self, grant: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        self.grant = Some(Arc::new(grant));
        self
    }

    /// The simple commands of the shell line in the input field `field`
    /// ([`shell::parse`]), each matched by a pattern of the words it starts with
    /// (`git commit`; a trailing `*` or `:*` is ignored). A line with parts that cannot be
    /// known before it runs, or that redirects output to a file, is not read whole. The grant
    /// for a command is its program and, for programs that have them, its subcommand
    /// ([`shell::suggest`]), and none for programs that would allow anything (`rm`, `sudo`,
    /// `bash`, `python`, `curl`, …).
    pub fn shell(field: impl Into<String>) -> Self {
        let field = field.into();
        Self {
            read: Arc::new(move |action| {
                let Some(line) = action.input[field.as_str()].as_str() else {
                    return (Vec::new(), false);
                };
                let parsed = shell::parse(line);
                let writes = parsed.commands.iter().any(|c| c.writes);
                let commands = parsed.commands.iter().map(|c| render(&c.words)).collect();
                (commands, !parsed.opaque && !writes)
            }),
            matches: Arc::new(|pattern, command| {
                let prefix = shell_prefix(pattern);
                !prefix.is_empty() && split(command).starts_with(&prefix)
            }),
            grant: Some(Arc::new(|command| {
                let words = split(command);
                let cmd = shell::Command {
                    words,
                    ..Default::default()
                };
                shell::suggest(&cmd).map(|prefix| prefix.join(" "))
            })),
        }
    }

    /// The path in the input field `field`, as written, matched by a glob: `*` and `?` within
    /// one path segment, `**` across segments (`src/**/*.rs`). The grant for a path is the path
    /// itself.
    pub fn glob(field: impl Into<String>) -> Self {
        let field = field.into();
        Self::new(
            move |action| {
                action.input[field.as_str()]
                    .as_str()
                    .map(|p| vec![p.to_owned()])
            },
            glob_matches,
        )
        .grant(|path| (!path.contains(['*', '?'])).then(|| path.to_owned()))
    }

    /// The host of the URL in the input field `field`, lowercased; not read when the field is
    /// not a URL with a host. Matched by the host (`docs.rs`), a pattern for its subdomains
    /// (`*.github.com`, not `github.com` itself), or `*` for any. The grant for a host is the
    /// host.
    pub fn host(field: impl Into<String>) -> Self {
        let field = field.into();
        Self::new(
            move |action| {
                let url = url::Url::parse(action.input[field.as_str()].as_str()?).ok()?;
                let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
                (!host.is_empty()).then(|| vec![host])
            },
            |pattern, host| {
                let pattern = pattern.to_ascii_lowercase();
                match pattern.strip_prefix("*.") {
                    _ if pattern == "*" => true,
                    Some(domain) => host
                        .strip_suffix(domain)
                        .is_some_and(|sub| sub.ends_with('.') && sub.len() > 1),
                    None => pattern == host,
                }
            },
        )
        .grant(|host| Some(host.to_owned()))
    }

    /// The resources of `action`, and whether that is all of them.
    pub fn read(&self, action: &Action) -> (Vec<String>, bool) {
        (self.read)(action)
    }

    /// Whether `pattern`, from a rule, matches `resource`.
    pub fn matches(&self, pattern: &str, resource: &str) -> bool {
        (self.matches)(pattern, resource)
    }

    /// The grant for `resource`, if one is safe to offer.
    pub fn grant_for(&self, resource: &str) -> Option<String> {
        self.grant.as_ref().and_then(|g| g(resource))
    }
}

/// The words of a shell prefix pattern, a trailing `*` or `:*` dropped.
fn shell_prefix(pattern: &str) -> Vec<String> {
    let mut words: Vec<String> = pattern.split_whitespace().map(str::to_owned).collect();
    if let Some(last) = words.last_mut() {
        if last == "*" {
            words.pop();
        } else if let Some(s) = last.strip_suffix(":*") {
            *last = s.to_owned();
        }
    }
    words
}

/// A command's words as one string, quoting those that need it, so [`split`] gives them back.
fn render(words: &[String]) -> String {
    let plain = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_./:=@%+,-$~".contains(c))
    };
    let quoted: Vec<String> = words
        .iter()
        .map(|w| match plain(w) {
            true => w.clone(),
            false => format!("'{}'", w.replace('\'', r"'\''")),
        })
        .collect();
    quoted.join(" ")
}

/// The words of a string [`render`] made.
fn split(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let (mut word, mut started, mut quoted) = (String::new(), false, false);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if !quoted => {
                word.extend(chars.next());
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

/// Whether the glob `pattern` matches `path`: `*` and `?` within a segment, `**` across them.
fn glob_matches(pattern: &str, path: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = path.chars().collect();
    let n = s.len();
    let mut dp = vec![false; n + 1];
    let mut next = vec![false; n + 1];
    dp[0] = true;

    let mut pi = 0;
    while pi < p.len() {
        next.fill(false);
        match &p[pi..] {
            ['*', '*', '/', ..] => {
                // Zero or more whole segments.
                let mut open = false;
                for j in 0..=n {
                    if dp[j] {
                        next[j] = true;
                        open = true;
                    }
                    if open && j < n && s[j] == '/' {
                        next[j + 1] = true;
                    }
                }
                pi += 3;
            }
            ['*', '*', ..] => {
                let mut open = false;
                for j in 0..=n {
                    if dp[j] {
                        open = true;
                    }
                    if open {
                        next[j] = true;
                    }
                }
                pi += 2;
            }
            ['*', ..] => {
                let mut open = false;
                for j in 0..=n {
                    if dp[j] {
                        open = true;
                    }
                    if open {
                        next[j] = true;
                    }
                    if j < n && s[j] == '/' {
                        open = false;
                    }
                }
                pi += 1;
            }
            ['?', ..] => {
                for j in 0..n {
                    if dp[j] && s[j] != '/' {
                        next[j + 1] = true;
                    }
                }
                pi += 1;
            }
            [c, ..] => {
                for j in 0..n {
                    if dp[j] && s[j] == *c {
                        next[j + 1] = true;
                    }
                }
                pi += 1;
            }
            [] => break,
        }
        std::mem::swap(&mut dp, &mut next);
    }
    dp[n]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_words_split_back_whole() {
        let words: Vec<String> = ["echo", "a b", "it's", "", "$HOME"]
            .map(String::from)
            .into();
        assert_eq!(split(&render(&words)), words);
    }

    #[test]
    fn globs_keep_stars_within_a_segment() {
        assert!(glob_matches("src/*.rs", "src/lib.rs"));
        assert!(!glob_matches("src/*.rs", "src/a/lib.rs"));
        assert!(glob_matches("src/**/*.rs", "src/lib.rs"));
        assert!(glob_matches("src/**/*.rs", "src/a/b/lib.rs"));
        assert!(glob_matches("**", "any/thing"));
        assert!(glob_matches("a?c", "abc") && !glob_matches("a?c", "a/c"));
    }

    #[test]
    fn pathological_globs_finish_in_polynomial_time() {
        let pattern = "*a".repeat(30) + "*b";
        let path = "a".repeat(60);
        assert!(!glob_matches(&pattern, &path));

        let deep = "**/".repeat(25) + "x";
        let deep_path = "a/".repeat(40) + "y";
        assert!(!glob_matches(&deep, &deep_path));
        assert!(glob_matches(&deep, &("a/".repeat(40) + "x")));
    }
}
