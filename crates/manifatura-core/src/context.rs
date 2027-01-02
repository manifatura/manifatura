//! The context: a projection of the session tree.
//!
//! The projection walks the path from the leaf to the root and folds tree records in order:
//! messages, state and compactions (a summary replacing everything before `first_kept`). Meta
//! records (model changes, labels) apply in log order wherever they sit. The leaf is where the
//! log last left it: its last tree entry, or its last [`Record::Branch`], whichever came later.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;

use crate::agent::Estimator;
use crate::record::{Entry, Record};
use crate::types::{Content, Effort, EffortChoice, Message, Role, ToolCall};

/// A read-only summary of a session's current branch ([`Session::inspect`](crate::Session::inspect)).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
pub struct SessionSnapshot {
    /// The entry id the next tree record will follow; `None` on an empty branch.
    pub leaf: Option<String>,
    /// The entry id of the latest message on the current branch, if any.
    pub last_message_entry: Option<String>,
    /// The role of the latest message on the current branch, if any.
    pub last_role: Option<Role>,
    /// Tool calls on the last assistant message that have no recorded result yet.
    pub unanswered_calls: Vec<ToolCall>,
    /// The entry id of the most recent [`Record::Branch`], if the session has ever branched.
    pub last_branch: Option<String>,
    /// Total number of entries stored in this session log.
    pub entry_count: usize,
}

/// A session's effort choice: `None` until it makes one.
type Choice = Option<EffortChoice>;

#[derive(Default)]
pub(crate) struct Live {
    pub leaf: Option<String>,
    /// The entry id of the most recent `Record::Branch` in the session log.
    pub last_branch: Option<String>,
    /// Total number of entries stored in the session log.
    pub entry_count: usize,
    pub messages: Vec<Message>,
    /// The entry id of each message; empty for messages the projection synthesised.
    pub ids: Vec<String>,
    pub state: Arc<BTreeMap<String, Value>>,
    pub model: Option<String>,
    /// The session's effort.
    pub reasoning: Choice,
    pub label: Option<String>,
    /// The latest summary in the context.
    pub summary: Option<String>,
    /// Provider-reported tokens for the context up to `.1` messages.
    pub measured: Option<(u64, usize)>,
    /// Estimated tokens of the last request's system prompt and tools; `None` until one is sent.
    pub prompt: Option<u64>,
    /// Where the effort changed after the conversation began: after the message with entry id
    /// `.0`, from `.1` to `.2`, each as [`Live::reasoning`] has it. Changes stay where they
    /// were made, so a request sends them in the same place every time.
    pub effort_changes: Vec<(String, Choice, Choice)>,
}

/// Where the effort changed along `path`, in log order: each change after the last message of
/// the path logged before it. A change before any message is the effort the conversation
/// starts at, not a change.
fn effort_changes(entries: &[Entry], path: &[&Entry]) -> Vec<(String, Choice, Choice)> {
    let on_path: HashSet<&str> = path.iter().map(|e| e.id.as_str()).collect();
    let mut after: Option<&str> = None;
    let mut effort = None;
    let mut changes = Vec::new();
    for e in entries {
        match &e.record {
            Record::Message { .. } if on_path.contains(e.id.as_str()) => after = Some(&e.id),
            Record::ModelChange {
                reasoning: Some(to),
                ..
            } => {
                if let Some(after) = after
                    && effort != Some(*to)
                {
                    changes.push((after.to_string(), effort, Some(*to)));
                }
                effort = Some(*to);
            }
            _ => {}
        }
    }
    changes
}

/// The tree entries from the first to `leaf`, without meta records.
pub(crate) fn path_to<'a>(entries: &'a [Entry], leaf: Option<&str>) -> Vec<&'a Entry> {
    let by_id: HashMap<&str, &Entry> = entries
        .iter()
        .filter(|e| !e.record.is_meta())
        .map(|e| (e.id.as_str(), e))
        .collect();
    let mut path = Vec::new();
    let mut cur = leaf.and_then(|l| by_id.get(l).copied());
    while let Some(e) = cur {
        path.push(e);
        cur = e.parent_id.as_deref().and_then(|p| by_id.get(p).copied());
    }
    path.reverse();
    path
}

impl Live {
    /// The context where the log left it: at its last tree entry, or at its last
    /// [`Record::Branch`] when that came later.
    pub fn project(entries: &[Entry]) -> Self {
        let leaf = entries.iter().rev().find_map(|e| match &e.record {
            Record::Branch { leaf } => Some(leaf.as_deref()),
            r if !r.is_meta() => Some(Some(e.id.as_str())),
            _ => None,
        });
        Self::project_at(entries, leaf.flatten())
    }

    /// The context at `leaf` (`None`: an empty context whose next entry starts a new root).
    pub fn project_at(entries: &[Entry], leaf: Option<&str>) -> Self {
        let mut live = Live::default();
        for e in entries.iter().filter(|e| e.record.is_meta()) {
            live.apply(e);
        }
        let path = path_to(entries, leaf);
        for e in &path {
            live.apply(e);
        }
        live.entry_count = entries.len();
        live.last_branch = entries.iter().rev().find_map(|e| match &e.record {
            Record::Branch { .. } => Some(e.id.clone()),
            _ => None,
        });
        live.effort_changes = effort_changes(entries, &path);
        live
    }

    /// Folds one entry into the context. Used both for projection and for every append.
    pub fn apply(&mut self, e: &Entry) {
        self.entry_count += 1;
        if !e.record.is_meta() {
            self.leaf = Some(e.id.clone());
        }
        match &e.record {
            Record::Message { message } => self.push(message.clone(), e.id.clone()),
            Record::State { key, value } => {
                let state = Arc::make_mut(&mut self.state);
                if value.is_null() {
                    state.remove(key);
                } else {
                    state.insert(key.clone(), value.clone());
                }
            }
            Record::Compaction {
                summary,
                first_kept,
                ..
            } => {
                if let Some(i) = self.ids.iter().position(|id| id == first_kept) {
                    self.messages.drain(..i);
                    self.ids.drain(..i);
                    let head = Message::user(summary.clone());
                    self.messages.insert(0, head);
                    self.ids.insert(0, e.id.clone());
                    self.summary = Some(summary.clone());
                    self.measured = None;
                }
            }
            Record::ModelChange { model, reasoning } => {
                if model.is_some() {
                    self.model = model.clone();
                }
                if reasoning.is_some() {
                    if let Some(after) = self.ids.last().filter(|id| !id.is_empty())
                        && *reasoning != self.reasoning
                    {
                        self.effort_changes
                            .push((after.clone(), self.reasoning, *reasoning));
                    }
                    self.reasoning = *reasoning;
                }
            }
            Record::ModelCall { call } => {
                let u = &call.usage;
                let measured = u.input + u.cache_read + u.cache_write + u.output;
                if measured > 0 {
                    self.measured = Some((measured, self.messages.len()));
                }
            }
            Record::Label { name } => self.label = Some(name.clone()),
            Record::Branch { .. } => self.last_branch = Some(e.id.clone()),
            // The projection's leaf; an append never applies one.
            Record::Header { .. } | Record::Custom { .. } => {}
        }
    }

    /// The entry id of the latest message on the current branch, if any.
    pub fn last_message_entry(&self) -> Option<&str> {
        self.ids
            .last()
            .filter(|id| !id.is_empty())
            .map(String::as_str)
    }

    /// A read-only projection summary for [`Session::inspect`](crate::Session::inspect).
    pub fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            leaf: self.leaf.clone(),
            last_message_entry: self.last_message_entry().map(str::to_string),
            last_role: self.messages.last().map(|m| m.role),
            unanswered_calls: self.unanswered(),
            last_branch: self.last_branch.clone(),
            entry_count: self.entry_count,
        }
    }

    /// The messages for a request: the context, with a [`Content::EffortChange`] where the
    /// effort changed while the session was open. `inherited` is the effort when the session
    /// chose none (the agent's).
    pub fn request_messages(&self, inherited: Option<Effort>) -> Vec<Message> {
        let mut out = self.messages.clone();
        // From the last, so earlier positions stay put; a change whose message a compaction
        // replaced is behind the summary.
        for (after, from, to) in self.effort_changes.iter().rev() {
            let Some(i) = self.ids.iter().position(|id| id == after) else {
                continue;
            };
            let effort = |c: &Choice| c.map_or(inherited, Option::from);
            let (from, to) = (effort(from), effort(to));
            // A choice of what the agent already asked for changes nothing.
            if from == to {
                continue;
            }
            let change = Content::EffortChange { from, to };
            out.insert(i + 1, Message::new(Role::System, vec![change]));
        }
        out
    }

    fn push(&mut self, message: Message, id: String) {
        self.messages.push(message);
        self.ids.push(id);
    }

    /// The tool calls at the end of the context that have no result: a batch cut off when the
    /// process stopped, or a turn that failed before recording it.
    pub fn unanswered(&self) -> Vec<ToolCall> {
        let Some(last) = self.messages.iter().rposition(|m| m.role != Role::Tool) else {
            return Vec::new();
        };
        if self.messages[last].role != Role::Assistant {
            return Vec::new();
        }
        let answered: HashSet<&str> = self.messages[last + 1..]
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                Content::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        self.messages[last]
            .tool_calls()
            .into_iter()
            .filter(|c| !answered.contains(c.id.as_str()))
            .collect()
    }

    /// Input tokens for a request whose system prompt and tools come to `prompt` tokens: what
    /// the provider last reported, and `estimator`'s count of the messages since. Without an
    /// estimator, only what the provider reported.
    pub fn estimate(&self, estimator: Option<&dyn Estimator>, prompt: u64) -> u64 {
        let count = |messages: &[Message]| -> u64 {
            estimator.map_or(0, |e| messages.iter().map(|m| e.message(m)).sum())
        };
        if let Some((tokens, n)) = self.measured
            && n <= self.messages.len()
        {
            return tokens + count(&self.messages[n..]);
        }
        prompt + count(&self.messages)
    }

    /// `estimator`'s count of the messages alone; 0 without one.
    pub fn messages_tokens(&self, estimator: Option<&dyn Estimator>) -> u64 {
        estimator.map_or(0, |e| self.messages.iter().map(|m| e.message(m)).sum())
    }

    /// The index where the recent window starts: the suffix from it holds at least
    /// `keep_recent` tokens (or is the whole context).
    fn recent_start(&self, estimator: Option<&dyn Estimator>, keep_recent: u64) -> usize {
        let mut tokens = 0;
        for i in (0..self.messages.len()).rev() {
            tokens += estimator.map_or(0, |e| e.message(&self.messages[i]));
            if tokens >= keep_recent {
                return i;
            }
        }
        0
    }

    /// Where a summary may end: the start of the recent window, moved back so it never
    /// separates tool results from the call that produced them. `None` when nothing before it
    /// is worth summarising.
    pub fn cut_point(&self, estimator: Option<&dyn Estimator>, keep_recent: u64) -> Option<usize> {
        let mut cut = self.recent_start(estimator, keep_recent);
        while cut > 0 && self.messages[cut].role == Role::Tool {
            cut -= 1;
        }
        // Index 0 is the previous summary or the first message: summarising only it gains nothing.
        (cut >= 2 && !self.ids[cut].is_empty()).then_some(cut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Entry;

    fn chain(records: Vec<Record>) -> Vec<Entry> {
        let mut out: Vec<Entry> = Vec::new();
        let mut parent = None;
        for r in records {
            let meta = r.is_meta();
            let e = Entry::new(if meta { None } else { parent.clone() }, r);
            if !meta {
                parent = Some(e.id.clone());
            }
            out.push(e);
        }
        out
    }

    fn msg(m: Message) -> Record {
        Record::Message { message: m }
    }

    fn call(id: &str) -> Message {
        Message::new(
            Role::Assistant,
            vec![Content::ToolCall {
                id: id.into(),
                name: "read".into(),
                input: serde_json::json!({}),
            }],
        )
    }

    fn answer(id: &str) -> Message {
        Message::new(
            Role::Tool,
            vec![Content::ToolResult {
                call_id: id.into(),
                output: "ok".into(),
                is_error: false,
                media: vec![],
            }],
        )
    }

    #[test]
    fn compactions_apply_by_id() {
        let mut entries = chain(vec![
            msg(Message::user("first")),
            msg(Message::assistant("one")),
            msg(Message::user("second")),
            msg(Message::assistant("two")),
        ]);
        let second = entries[2].id.clone();
        let leaf = entries.last().unwrap().id.clone();
        entries.push(Entry::new(
            Some(leaf),
            Record::Compaction {
                summary: "talked twice".into(),
                first_kept: second,
                tokens_before: 9,
                details: None,
            },
        ));
        let live = Live::project(&entries);
        let texts: Vec<String> = live.messages.iter().map(Message::text).collect();
        assert_eq!(
            texts,
            ["talked twice".to_string(), "second".into(), "two".into()]
        );
        assert_eq!(live.summary.as_deref(), Some("talked twice"));
    }

    #[test]
    fn project_at_follows_a_branch() {
        let entries = chain(vec![msg(Message::user("a")), msg(Message::assistant("b"))]);
        let live = Live::project_at(&entries, Some(&entries[0].id));
        assert_eq!(live.messages.len(), 1);
        assert_eq!(live.leaf.as_deref(), Some(entries[0].id.as_str()));
        assert!(Live::project_at(&entries, None).messages.is_empty());
    }

    #[test]
    fn calls_without_results_at_the_end_are_unanswered_and_not_made_up() {
        let entries = chain(vec![msg(Message::user("go")), msg(call("a"))]);
        let live = Live::project(&entries);
        assert_eq!(live.messages.len(), 2);
        let ids: Vec<String> = live.unanswered().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, ["a"]);

        let entries = chain(vec![
            msg(Message::user("go")),
            msg(call("a")),
            msg(answer("a")),
        ]);
        assert!(Live::project(&entries).unanswered().is_empty());
    }

    #[test]
    fn cut_respects_the_recent_window_and_tool_pairs() {
        let big = "x".repeat(4_000);
        let result = |id: &str| {
            Message::new(
                Role::Tool,
                vec![Content::ToolResult {
                    call_id: id.into(),
                    output: big.clone(),
                    is_error: false,
                    media: vec![],
                }],
            )
        };
        let entries = chain(vec![
            msg(Message::user("go")),
            msg(call("a")),
            msg(result("a")),
            msg(call("b")),
            msg(result("b")),
            msg(Message::assistant("done")),
        ]);
        let live = Live::project(&entries);
        // The recent window starts at result "b"; the cut moves back to its call.
        assert_eq!(live.cut_point(Some(&Bytes), 4_000), Some(3));
        assert_eq!(live.cut_point(Some(&Bytes), 1_000_000), None);
    }

    /// A token a byte of text or tool output.
    struct Bytes;

    impl Estimator for Bytes {
        fn message(&self, m: &Message) -> u64 {
            m.content
                .iter()
                .map(|c| match c {
                    Content::Text { text, .. } => text.len() as u64,
                    Content::ToolResult { output, .. } => output.len() as u64,
                    _ => 0,
                })
                .sum()
        }
        fn prompt(&self, system: &str, _: &[crate::ToolSpec]) -> u64 {
            system.len() as u64
        }
    }

    #[test]
    fn without_an_estimator_context_use_is_what_the_provider_reported() {
        let mut live = Live::project(&chain(vec![msg(Message::user("go"))]));
        assert_eq!(live.estimate(None, 0), 0);
        assert_eq!(live.estimate(Some(&Bytes), 10), 12);
        live.measured = Some((500, 1));
        live.push(Message::assistant("done"), "b".into());
        assert_eq!(live.estimate(None, 0), 500);
        assert_eq!(live.estimate(Some(&Bytes), 10), 504);
    }

    #[test]
    fn meta_records_apply_from_the_log_and_state_follows_the_path() {
        let entries = chain(vec![
            msg(Message::user("a")),
            Record::State {
                key: "k".into(),
                value: serde_json::json!(1),
            },
            Record::ModelChange {
                model: Some("x/y".into()),
                reasoning: None,
            },
            Record::ModelChange {
                model: None,
                reasoning: Some(EffortChoice::Set(Effort::Off)),
            },
            Record::Label {
                name: "fix bug".into(),
            },
        ]);
        let live = Live::project(&entries);
        assert_eq!(live.model.as_deref(), Some("x/y"));
        assert_eq!(live.reasoning, Some(EffortChoice::Set(Effort::Off)));
        assert_eq!(live.label.as_deref(), Some("fix bug"));
        assert_eq!(live.state.get("k"), Some(&serde_json::json!(1)));
        assert!(
            Live::project_at(&entries, Some(&entries[0].id))
                .state
                .is_empty()
        );
    }
}
