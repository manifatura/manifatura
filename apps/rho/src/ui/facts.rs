//! The line under each turn: the model, how long the turn took, how fast the model wrote, and what it cost:
//! `anthropic/claude-opus-5-5 · 12s · 45.2 tok/s · $0.031`. Parts nobody knows are left out.

use manifatura::{Entry, ModelCall, Record, Role, Timing};

use super::tasks::duration;

/// One model call of a turn, as the line needs it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Call {
    pub(crate) model: String,
    pub(crate) output: u64,
    pub(crate) timing: Timing,
    /// Its cost in picodollars; `None` when it could not be priced.
    pub(crate) cost: Option<u64>,
}

impl Call {
    pub(crate) fn new(call: &ModelCall, cost: Option<u64>) -> Self {
        Self {
            model: call.model.clone(),
            output: call.usage.output,
            timing: call.timing,
            cost,
        }
    }
}

/// The line for a turn of `calls` that took `seconds`; `None` for a turn without a model call.
pub(crate) fn line(calls: &[Call], seconds: Option<u64>) -> Option<String> {
    let last = calls.last()?;
    let mut parts = vec![last.model.clone()];
    if let Some(seconds) = seconds {
        parts.push(duration(seconds));
    }
    if let Some(rate) = tokens_per_second(calls) {
        parts.push(format!("{rate:.1} tok/s"));
    }
    let priced: Vec<u64> = calls.iter().filter_map(|c| c.cost).collect();
    let total: u64 = priced.iter().sum();
    // Unbilled calls cost nothing, and show nothing.
    if total > 0 {
        let more = if priced.len() < calls.len() { "+" } else { "" };
        parts.push(format!("{}{more}", crate::pricing::dollars(total)));
    }
    Some(parts.join(" · "))
}

/// Output tokens (reasoning included) over the time they streamed, from each call's first token to its end, summed
/// over the turn's calls; the wait for the first token is not counted. `None` unless every call says when its first
/// token came.
fn tokens_per_second(calls: &[Call]) -> Option<f64> {
    let mut output = 0;
    let mut ms = 0;
    for call in calls {
        let first = call.timing.first_token_ms?;
        output += call.output;
        ms += call.timing.total_ms.saturating_sub(first);
    }
    (output > 0 && ms > 0).then(|| output as f64 / (ms as f64 / 1000.0))
}

/// The branch a session's log (`entries`) left off on, first entry to last: as the conversation it shows, read
/// without waiting on a turn under way.
pub(crate) fn branch(entries: &[Entry]) -> Vec<&Entry> {
    let leaf = entries.iter().rev().find_map(|e| match &e.record {
        Record::Branch { leaf } => Some(leaf.as_deref()),
        r if !r.is_meta() => Some(Some(e.id.as_str())),
        _ => None,
    });
    let by_id: std::collections::HashMap<&str, &Entry> = entries
        .iter()
        .filter(|e| !e.record.is_meta())
        .map(|e| (e.id.as_str(), e))
        .collect();
    let mut path = Vec::new();
    let mut at = leaf.flatten().and_then(|l| by_id.get(l).copied());
    while let Some(e) = at {
        path.push(e);
        at = e.parent_id.as_deref().and_then(|p| by_id.get(p).copied());
    }
    path.reverse();
    path
}

/// The line for each turn of a stored branch (`path`), by the turn's place among its user messages: a turn starts at
/// a user message and runs to the next. Its time runs from that message to the turn's last record.
pub(crate) fn turns(path: &[&Entry]) -> Vec<Option<String>> {
    struct Turn {
        start: u64,
        end: u64,
        calls: Vec<ModelCall>,
        costs: Vec<Option<u64>>,
    }
    let mut turns: Vec<Turn> = Vec::new();
    for e in path.iter().copied() {
        match &e.record {
            Record::Message { message } if message.role == Role::User => turns.push(Turn {
                start: e.ts,
                end: e.ts,
                calls: Vec::new(),
                costs: Vec::new(),
            }),
            record => {
                let Some(turn) = turns.last_mut() else {
                    continue;
                };
                turn.end = e.ts;
                match record {
                    Record::ModelCall { call } => turn.calls.push(call.clone()),
                    Record::Custom { kind, data } if kind == crate::pricing::COST_KIND => {
                        turn.costs.push(data["cost"].as_u64())
                    }
                    _ => {}
                }
            }
        }
    }
    turns
        .into_iter()
        .map(|turn| {
            // A call's cost is saved after it, in order; a call without one (an older rho's) is unknown.
            let calls: Vec<Call> = turn
                .calls
                .iter()
                .enumerate()
                .map(|(i, call)| Call::new(call, turn.costs.get(i).copied().flatten()))
                .collect();
            line(&calls, Some(turn.end.saturating_sub(turn.start) / 1000))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::{Message, Usage};
    use serde_json::json;

    fn call(output: u64, first: Option<u64>, total: u64, cost: Option<u64>) -> Call {
        Call {
            model: "anthropic/claude-opus-5-5".into(),
            output,
            timing: Timing {
                first_token_ms: first,
                total_ms: total,
            },
            cost,
        }
    }

    #[test]
    fn a_turn_shows_its_model_time_speed_and_cost() {
        // 900 tokens over 2s and 100 over 1s of streaming: 1000 over 3s.
        let calls = [
            call(900, Some(500), 2_500, Some(20_000_000_000)),
            call(100, Some(200), 1_200, Some(11_000_000_000)),
        ];
        assert_eq!(
            line(&calls, Some(12)).unwrap(),
            "anthropic/claude-opus-5-5 · 12s · 333.3 tok/s · $0.031"
        );
    }

    #[test]
    fn what_is_not_known_is_left_out_or_marked() {
        // No first token on a call: no speed. A call not priced: the total is marked.
        let calls = [
            call(10, None, 1_000, Some(20_000_000_000)),
            call(10, Some(1), 9, None),
        ];
        assert_eq!(
            line(&calls, None).unwrap(),
            "anthropic/claude-opus-5-5 · $0.020+"
        );
        // Unbilled: no cost at all.
        assert_eq!(
            line(&[call(10, Some(0), 1_000, Some(0))], Some(3)).unwrap(),
            "anthropic/claude-opus-5-5 · 3s · 10.0 tok/s"
        );
        assert_eq!(line(&[], Some(3)), None);
    }

    #[test]
    fn stored_turns_have_their_lines() {
        let mut last: Option<String> = None;
        let mut at = |ts: u64, record: Record| {
            let entry = Entry {
                ts,
                ..Entry::new(last.clone(), record)
            };
            last = Some(entry.id.clone());
            entry
        };
        let model_call = |output| Record::ModelCall {
            call: ModelCall {
                model: "openai/gpt-5.5".into(),
                usage: Usage {
                    output,
                    ..Usage::default()
                },
                timing: Timing {
                    first_token_ms: Some(0),
                    total_ms: 1_000,
                },
                stop: manifatura::StopReason::Stop,
            },
        };
        let cost = |pico: u64| Record::Custom {
            kind: crate::pricing::COST_KIND.into(),
            data: json!({ "cost": pico }),
        };
        let path = [
            at(
                1_000,
                Record::Message {
                    message: Message::user("a"),
                },
            ),
            at(
                2_000,
                Record::Message {
                    message: Message::assistant("r"),
                },
            ),
            at(2_000, model_call(50)),
            at(3_000, cost(40_000_000_000)),
            at(
                10_000,
                Record::Message {
                    message: Message::user("b"),
                },
            ),
            at(
                11_000,
                Record::Message {
                    message: Message::assistant("r"),
                },
            ),
            at(12_500, model_call(20)),
        ];
        assert_eq!(
            turns(&branch(&path)),
            [
                Some("openai/gpt-5.5 · 2s · 50.0 tok/s · $0.040".to_owned()),
                // Saved by a rho that did not price calls: no cost.
                Some("openai/gpt-5.5 · 2s · 20.0 tok/s".to_owned()),
            ]
        );
    }
}
