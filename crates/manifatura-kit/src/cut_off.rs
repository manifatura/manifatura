//! Replies cut off at the output limit: core records them as the model's last word, since a
//! reply without tool calls ends the turn, and this keeps the turn going instead.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use manifatura_core::{Hooks, SessionId, StopReason, hook};

/// Keeps a turn going when the model's reply was cut off at the output limit
/// ([`StopReason::Length`]) with no tool calls, by sending `message` as a continuation, such as
/// "Your reply was cut off at the output limit. Continue from where you stopped."
///
/// It continues each time a reply is cut off; a step limit such as
/// [`max_steps`](crate::max_steps) bounds how often. A reply cut off in the middle of a tool
/// call fails the turn in core, so it never reaches here. What it notes is kept in memory, per
/// session; nothing is recorded.
///
/// ```
/// use manifatura_core::Agent;
/// use manifatura_kit as kit;
///
/// let agent = Agent::new("…").hooks(kit::continue_cut_off(
///     "Your reply was cut off at the output limit. Continue from where you stopped.",
/// ));
/// ```
pub fn continue_cut_off(message: impl Into<String>) -> Hooks {
    let message: String = message.into();
    let cut: Arc<Mutex<HashSet<SessionId>>> = Arc::default();
    let seen = cut.clone();
    Hooks::new()
        .on(move |e: hook::Response, cx| {
            let mut cut = seen.lock().unwrap();
            if e.stop == StopReason::Length && e.message.tool_calls().is_empty() {
                cut.insert(cx.session_id().clone());
            } else {
                cut.remove(cx.session_id());
            }
            async move { e }
        })
        .on(move |_: hook::TurnEnd, cx| {
            let was_cut = cut.lock().unwrap().remove(cx.session_id());
            let message = message.clone();
            async move {
                match was_cut {
                    true => hook::Next::Continue(message),
                    false => hook::Next::Done,
                }
            }
        })
}
