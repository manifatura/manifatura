//! The loop (pi's structure): stream, run tools, repeat. Every decision is a hook's; see
//! [`hook`](crate::hook) for the points and what each returns.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::{FutureExt, StreamExt};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::compact::{CompactCx, CompactPlan, CompactReport, Compactor};
use crate::context::Live;
use crate::error::{CompactionError, Error};
use crate::event::{Event, TurnStatus};
use crate::hook::InputKind;
use crate::hook::{self, CompactDecision, Next, Recover, UnfinishedDecision};
use crate::hooks::HookCx;
use crate::provider::Abort;
use crate::record::{Entry, Record, StoreError, new_id, now_ms};
use crate::runtime::{Queued, Reply, Runtime, Shared, Suspended, TurnOutcome};
use crate::tool::{Tool, ToolCx, ToolFailure, ToolOutcome, ToolResult, Writes};
use crate::types::{
    Content, ErrorKind, Message, ModelCall, ModelRequest, ProviderError, Response, Role,
    StopReason, StreamEvent, Timing, ToolCall, ToolSpec, Usage,
};

pub(crate) enum TurnInput {
    Prompt(String),
    Resume,
}

pub(crate) struct TurnJob {
    pub id: String,
    pub input: TurnInput,
    pub abort: Abort,
    /// For a child's turn: aborting this aborts the turn.
    pub link: Option<Abort>,
    pub done: oneshot::Sender<Result<TurnOutcome, Error>>,
}

/// Why a turn stopped early.
enum Stop {
    Failed(Error),
    Suspended { kind: String, data: Value },
    Aborted,
}

enum BodyOutcome {
    Replied(Option<Message>),
    Suspended { kind: String, data: Value },
}

impl From<StoreError> for Stop {
    fn from(e: StoreError) -> Self {
        Stop::Failed(Error::Store(e))
    }
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        match e {
            Error::Aborted => Stop::Aborted,
            e => Stop::Failed(e),
        }
    }
}

pub(crate) async fn run(
    shared: &Arc<Shared>,
    live: &mut Live,
    job: &TurnJob,
) -> Result<TurnOutcome, Error> {
    let turn = job.id.as_str();
    let cx = shared.cx(live, Some(turn), None, &job.abort);
    shared
        .emit(&cx, Event::TurnStarted { turn: turn.into() })
        .await;
    let mut usage = Usage::default();
    let result = match body(shared, live, job, &mut usage).await {
        Ok(outcome) => Ok(outcome),
        Err(Stop::Suspended { kind, data }) => Ok(BodyOutcome::Suspended { kind, data }),
        Err(Stop::Failed(e)) => Err(e),
        // A hook that stopped or suspended the turn and aborted it, to cut a running call short,
        // ends it as stopped or suspended rather than aborted.
        Err(Stop::Aborted) => {
            let (stop, suspend) = {
                let mut ops = shared.ops.lock().unwrap();
                (ops.stop.take(), ops.suspend.take())
            };
            if let Some(stopped) = stop {
                Err(Error::Stopped(stopped))
            } else if let Some((kind, data)) = suspend {
                Ok(BodyOutcome::Suspended { kind, data })
            } else {
                Err(Error::Aborted)
            }
        }
    };
    drop_queued(shared, turn);
    let cx = shared.cx(live, Some(turn), None, &job.abort);
    let status = result
        .as_ref()
        .map(|o| match o {
            BodyOutcome::Replied(_) => TurnStatus::Completed,
            BodyOutcome::Suspended { kind, data } => TurnStatus::Suspended {
                kind: kind.clone(),
                data: data.clone(),
            },
        })
        .map_err(Error::clone);
    shared
        .emit(
            &cx,
            Event::TurnCompleted {
                turn: turn.into(),
                result: status,
                usage: usage.clone(),
            },
        )
        .await;
    result.map(|outcome| match outcome {
        BodyOutcome::Replied(last) => TurnOutcome::Replied(Reply {
            turn: turn.into(),
            text: last.as_ref().map(Message::text).unwrap_or_default(),
            message: last,
            usage,
        }),
        BodyOutcome::Suspended { kind, data } => TurnOutcome::Suspended(Suspended {
            turn: turn.into(),
            kind,
            data,
            usage,
        }),
    })
}

/// Stops taking steers, and tells watchers the ones still queued won't be placed.
pub(crate) fn drop_queued(shared: &Shared, turn: &str) {
    let left = {
        let mut queue = shared.queue.lock().unwrap();
        queue.running = None;
        std::mem::take(&mut queue.steer)
    };
    for q in left {
        shared.dropped(turn, &q.id);
    }
}

async fn body(
    shared: &Arc<Shared>,
    live: &mut Live,
    job: &TurnJob,
    usage: &mut Usage,
) -> Result<BodyOutcome, Stop> {
    let turn = job.id.as_str();
    let abort = &job.abort;
    let agent = &shared.agent;

    // `step` numbers the turn's model calls for hooks.
    let mut step = 0;
    let mut failures = 0;

    match &job.input {
        TurnInput::Prompt(text) => {
            // Calls an earlier turn or process left without a result get resolved first, so the
            // context stays a valid conversation.
            match handle_unfinished(shared, live, turn, abort).await? {
                UnfinishedOutcome::None | UnfinishedOutcome::Completed { .. } => {}
                UnfinishedOutcome::Suspended { kind, data } => {
                    shared.dropped(turn, turn);
                    return Ok(BodyOutcome::Suspended { kind, data });
                }
            }

            let prompt = Queued {
                id: job.id.clone(),
                text: text.clone(),
                kind: InputKind::Prompt,
            };
            if !record_input(shared, live, turn, abort, vec![prompt]).await? {
                return Ok(BodyOutcome::Replied(None));
            }
            let cx = shared.cx(live, Some(turn), None, abort);
            shared.hooks.run(hook::TurnStart, &cx).await;
        }
        TurnInput::Resume => {
            let cx = shared.cx(live, Some(turn), None, abort);
            shared.hooks.run(hook::TurnStart, &cx).await;
            flush_turn(shared, live, turn, abort).await?;
            if abort.is_aborted() {
                return Err(Stop::Aborted);
            }
            match handle_unfinished(shared, live, turn, abort).await? {
                UnfinishedOutcome::Suspended { kind, data } => {
                    return Ok(BodyOutcome::Suspended { kind, data });
                }
                UnfinishedOutcome::Completed { terminate: true } => {
                    let last = live
                        .messages
                        .iter()
                        .rev()
                        .find(|m| m.role == Role::Assistant)
                        .cloned()
                        .unwrap_or_else(|| Message::assistant(""));
                    if let Some(done) =
                        finish_turn(shared, live, turn, None, abort, &last, usage, &[]).await?
                    {
                        return Ok(BodyOutcome::Replied(Some(done)));
                    }
                }
                UnfinishedOutcome::Completed { terminate: false } => {
                    let steered = std::mem::take(&mut shared.queue.lock().unwrap().steer);
                    record_input(shared, live, turn, abort, steered).await?;
                }
                UnfinishedOutcome::None => match live.messages.last() {
                    None => {
                        flush_turn(shared, live, turn, abort).await?;
                        return Ok(BodyOutcome::Replied(None));
                    }
                    Some(m) if m.role == Role::Assistant => {
                        let m = m.clone();
                        flush_turn(shared, live, turn, abort).await?;
                        return Ok(BodyOutcome::Replied(Some(m)));
                    }
                    Some(_) => {}
                },
            }
        }
    }

    loop {
        flush_turn(shared, live, turn, abort).await?;
        if abort.is_aborted() {
            return Err(Stop::Aborted);
        }
        let Some(model) = shared.model(live) else {
            return Err(Stop::Failed(Error::NoModel));
        };
        step += 1;

        let cx = shared.cx(live, Some(turn), Some(step), abort);
        let s = shared
            .hooks
            .run(
                hook::Step {
                    instructions: agent.instructions.clone(),
                    tools: agent.tools.clone(),
                },
                &cx,
            )
            .await;
        // Notes and state a `Step` hook wrote reach this step's request.
        flush_turn(shared, live, turn, abort).await?;
        let mut cx = shared.cx(live, Some(turn), Some(step), abort);
        cx.tools = Arc::from(s.tools.as_slice());
        let specs: Vec<ToolSpec> = s
            .tools
            .iter()
            .filter(|t| !t.is_deferred())
            .map(|t| t.spec().clone())
            .collect();
        let context = shared
            .hooks
            .run(
                hook::Context {
                    messages: live.request_messages(agent.reasoning),
                },
                &cx,
            )
            .await;
        let mut request = ModelRequest::new(model, context.messages)
            .system(s.instructions.clone())
            .tools(specs);
        request.max_tokens = agent.max_tokens;
        request.reasoning = live.reasoning.map_or(agent.reasoning, Option::from);
        let mut request = shared
            .hooks
            .run(hook::Request { request }, &cx)
            .await
            .request;
        for_model(&mut request.messages, &request.model);
        if shared
            .rt
            .provider
            .model_info(&request.model)
            .is_some_and(|info| info.images == Some(false))
        {
            without_images(&mut request.messages);
        }
        let model = request.model.clone();
        let window = shared.window(&request.model);
        // Measured once: the estimate after the response needs it only if the provider
        // reports no usage.
        let prompt = shared.prompt_tokens(&request.system, &request.tools);
        live.prompt = Some(prompt);
        shared
            .emit(
                &cx,
                Event::StepStarted {
                    turn: turn.into(),
                    step,
                    context_tokens: live.estimate(shared.estimator(), prompt),
                    context_window: window,
                },
            )
            .await;

        let Some((mut resp, timing)) = stream(shared, &cx, turn, request, abort).await else {
            return Err(Stop::Aborted);
        };
        stamp_origin(&mut resp.message, &model);
        *usage += resp.usage.clone();
        // A reply cut off in the middle of a tool call failed: its calls are incomplete.
        if resp.stop == StopReason::Length && !resp.message.tool_calls().is_empty() {
            resp.stop = StopReason::Error(ProviderError::new(
                ErrorKind::OutputLimit,
                "the reply reached the output token limit in the middle of a tool call",
            ));
        }
        match &resp.stop {
            StopReason::Error(e) => {
                failures += 1;
                // What a failed call used still counts toward the session's spend.
                if resp.usage != Usage::default() {
                    let call = ModelCall {
                        model: model.clone(),
                        usage: resp.usage.clone(),
                        timing,
                        stop: resp.stop.clone(),
                    };
                    append(shared, live, vec![Record::ModelCall { call }]).await?;
                }
                let dropped = Event::MessageDropped { turn: turn.into() };
                shared.emit_at(&cx, dropped, live.leaf.clone()).await;
                let r = shared
                    .hooks
                    .run(
                        hook::ModelError {
                            error: e.clone(),
                            attempt: failures,
                        },
                        &cx,
                    )
                    .await;
                // A retry goes through the `Step` hooks again, as a model call like any other:
                // a hook that bounds steps bounds retries too.
                if r == Recover::Retry {
                    // Hooks see the retried step's number again; compaction a hook asked for
                    // runs first.
                    step -= 1;
                    continue;
                }
                return Err(Stop::Failed(Error::Model(e.clone())));
            }
            StopReason::Aborted => {
                let text: Vec<Content> = resp
                    .message
                    .content
                    .into_iter()
                    .filter(|c| matches!(c, Content::Text { .. }))
                    .collect();
                let mut records = Vec::new();
                if !text.is_empty() {
                    let message = Message::new(Role::Assistant, text);
                    records.push(Record::Message { message });
                }
                // What a stopped call used still counts toward the session's spend.
                if resp.usage != Usage::default() {
                    records.push(Record::ModelCall {
                        call: ModelCall {
                            model: model.clone(),
                            usage: resp.usage,
                            timing,
                            stop: StopReason::Aborted,
                        },
                    });
                }
                let text = records.first().and_then(|r| match r {
                    Record::Message { message } => Some(message.clone()),
                    _ => None,
                });
                let ids = append(shared, live, records).await?;
                if let (Some(message), Some(entry)) = (text, ids.into_iter().next()) {
                    let event = Event::MessageAppended {
                        turn: turn.into(),
                        entry,
                        message,
                        call: None,
                    };
                    shared.emit_at(&cx, event, live.leaf.clone()).await;
                }
                return Err(Stop::Aborted);
            }
            _ => {}
        }

        let resp = shared
            .hooks
            .run(
                hook::Response {
                    message: resp.message,
                    usage: resp.usage,
                    stop: resp.stop,
                },
                &cx,
            )
            .await;
        let message = resp.message;
        // Kept beside the reply, so the context's size, what the call used and why it stopped
        // survive a reopen.
        let call = ModelCall {
            model: model.clone(),
            usage: resp.usage.clone(),
            timing,
            stop: resp.stop.clone(),
        };
        let records = vec![
            Record::Message {
                message: message.clone(),
            },
            Record::ModelCall { call: call.clone() },
        ];
        let entry = append(shared, live, records).await?.remove(0);
        // Refresh boundary metadata (`leaf`, `last_message_entry`, `entry_count`) for post-append
        // events and tool hooks while preserving this step's tools.
        let tools_arc = cx.tools.clone();
        let mut cx = shared.cx(live, Some(turn), Some(step), abort);
        cx.tools = tools_arc;
        shared
            .emit_at(
                &cx,
                Event::MessageAppended {
                    turn: turn.into(),
                    entry,
                    message: message.clone(),
                    call: Some(call),
                },
                live.leaf.clone(),
            )
            .await;
        shared
            .hooks
            .run(
                hook::StepEnd {
                    usage: resp.usage,
                    context_tokens: live.estimate(shared.estimator(), prompt),
                    context_window: window,
                },
                &cx,
            )
            .await;

        let calls = message.tool_calls();
        let finished = if calls.is_empty() {
            true
        } else {
            match run_tools(shared, live, &cx, turn, &calls, &s.tools).await {
                BatchOutcome::Done(batch) => {
                    let terminate = batch.terminate;
                    commit(shared, live, &cx, turn, batch).await?;
                    terminate
                }
                BatchOutcome::Suspended { kind, data } => {
                    return Ok(BodyOutcome::Suspended { kind, data });
                }
            }
        };
        if !finished {
            let steered = std::mem::take(&mut shared.queue.lock().unwrap().steer);
            record_input(shared, live, turn, abort, steered).await?;
            continue;
        }

        if let Some(done) = finish_turn(
            shared,
            live,
            turn,
            Some(step),
            abort,
            &message,
            usage,
            &cx.tools,
        )
        .await?
        {
            return Ok(BodyOutcome::Replied(Some(done)));
        }
    }
}

/// Runs `TurnEnd` hooks and drains any continuation or queued steers. Returns `Some(message)` when
/// the turn is done, or `None` when a continuation/steer was recorded and the loop should go on.
#[allow(clippy::too_many_arguments)]
async fn finish_turn(
    shared: &Arc<Shared>,
    live: &mut Live,
    turn: &str,
    step: Option<usize>,
    abort: &Abort,
    message: &Message,
    usage: &Usage,
    tools: &[Tool],
) -> Result<Option<Message>, Stop> {
    let mut cx = shared.cx(live, Some(turn), step, abort);
    cx.tools = Arc::from(tools);
    let next = shared
        .hooks
        .run(
            hook::TurnEnd {
                message: message.clone(),
                usage: usage.clone(),
            },
            &cx,
        )
        .await;
    let mut more = match next {
        Next::Continue(text) => vec![Queued {
            id: new_id(),
            text,
            kind: InputKind::Continuation,
        }],
        Next::Done => Vec::new(),
    };
    loop {
        {
            let mut queue = shared.queue.lock().unwrap();
            more.append(&mut queue.steer);
            // Stop accepting steers in the same breath as finding none: one that arrives
            // after this is refused, so its sender can start a new turn instead.
            if more.is_empty() {
                queue.running = None;
            }
        }
        if more.is_empty() {
            flush_turn(shared, live, turn, abort).await?;
            return Ok(Some(message.clone()));
        }
        // Every one dropped by an `Input` hook: end, unless a steer arrived meanwhile.
        if record_input(shared, live, turn, abort, std::mem::take(&mut more)).await? {
            return Ok(None);
        }
    }
}

/// Runs the `Input` hooks on each message in order, and records each one they keep, after
/// what its hooks wrote. Returns whether any was recorded.
async fn record_input(
    shared: &Arc<Shared>,
    live: &mut Live,
    turn: &str,
    abort: &Abort,
    inputs: Vec<Queued>,
) -> Result<bool, Stop> {
    let mut recorded = false;
    for input in inputs {
        let cx = shared.cx(live, Some(turn), None, abort);
        let kept = shared
            .hooks
            .run(hook::Input::new(input.text, input.kind), &cx)
            .await;
        flush_turn(shared, live, turn, abort).await?;
        match kept {
            Some(kept) => {
                let message = Message::user(kept.text);
                let record = Record::Message { message };
                let entry = append(shared, live, vec![record]).await?.remove(0);
                let cx = shared.cx(live, Some(turn), None, abort);
                let placed = Event::InputPlaced {
                    turn: turn.into(),
                    id: input.id,
                    kind: input.kind,
                    entry,
                };
                shared.emit_at(&cx, placed, live.leaf.clone()).await;
                recorded = true;
            }
            // A continuation was never queued.
            None if input.kind == InputKind::Continuation => {}
            None => shared.dropped(turn, &input.id),
        }
    }
    Ok(recorded)
}

/// Streams one model call, forwarding deltas. `None` means the turn was aborted before the
/// provider returned a response.
/// Keeps provider state only where `model` wrote it: other models get a thinking block's
/// readable text, and a block with neither is left out.
fn for_model(messages: &mut [Message], model: &str) {
    for m in messages {
        m.content.retain_mut(|c| match c {
            Content::Thinking { text, native } => {
                if native
                    .as_ref()
                    .is_some_and(|n| n.origin.as_deref() != Some(model))
                {
                    *native = None;
                }
                !text.is_empty() || native.is_some()
            }
            _ => true,
        });
    }
}

/// What a model that reads no images gets in place of one a tool returned.
const NO_IMAGE: &str = "[image left out: this model reads no images]";

/// Puts a note in place of each image a tool returned. The session keeps them, for another
/// model to see.
fn without_images(messages: &mut [Message]) {
    for c in messages.iter_mut().flat_map(|m| &mut m.content) {
        if let Content::ToolResult { output, media, .. } = c {
            media.retain(|m| {
                if m.is_image() {
                    if !output.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(NO_IMAGE);
                }
                !m.is_image()
            });
        }
    }
}

/// Records `model` as the origin of the provider state in a reply.
fn stamp_origin(message: &mut Message, model: &str) {
    for c in &mut message.content {
        if let Content::Thinking {
            native: Some(n), ..
        } = c
            && n.origin.is_none()
        {
            n.origin = Some(model.to_string());
        }
    }
}

async fn stream(
    shared: &Shared,
    cx: &HookCx,
    turn: &str,
    req: ModelRequest,
    abort: &Abort,
) -> Option<(Response, Timing)> {
    // A level the model does not take fails here rather than at the provider.
    if let Some(info) = shared.rt.provider.model_info(&req.model)
        && let Err(e) = info.check(req.reasoning)
    {
        return Some((Response::failed(e), Timing::default()));
    }
    let sent = std::time::Instant::now();
    let ms = |at: std::time::Instant| at.duration_since(sent).as_millis() as u64;
    let mut first_token_ms = None;
    let mut stream = shared.rt.provider.stream(req, abort.clone());
    loop {
        let ev = tokio::select! {
            ev = stream.next() => ev,
            _ = abort.aborted() => return None,
        };
        if matches!(
            ev,
            Some(
                StreamEvent::TextDelta(_)
                    | StreamEvent::ReasoningDelta(_)
                    | StreamEvent::ToolCallStarted { .. }
            )
        ) {
            first_token_ms.get_or_insert_with(|| ms(std::time::Instant::now()));
        }
        let event = match ev {
            None => {
                return Some((
                    Response::error(
                        crate::types::ErrorKind::Other,
                        "provider stream ended without a final response",
                    ),
                    Timing::default(),
                ));
            }
            Some(StreamEvent::Done(r)) => {
                let timing = Timing {
                    first_token_ms,
                    total_ms: ms(std::time::Instant::now()),
                };
                return Some((r, timing));
            }
            Some(StreamEvent::MessageStarted { phase }) => Event::MessageStarted {
                turn: turn.into(),
                phase,
            },
            Some(StreamEvent::TextDelta(text)) => Event::TextDelta {
                turn: turn.into(),
                text,
            },
            Some(StreamEvent::ReasoningDelta(text)) => Event::ReasoningDelta {
                turn: turn.into(),
                text,
            },
            Some(StreamEvent::ToolCallStarted { .. }) => continue,
        };
        shared.emit(cx, event).await;
    }
}

type StateWrites = Vec<(String, Value)>;

/// Custom records, each with the entry id it is stored under.
type Customs = Vec<(String, String, Value)>;

/// What one call wrote through its [`ToolCx`]: state, then custom records.
#[derive(Default)]
struct CallWrites {
    state: StateWrites,
    custom: Customs,
}

struct Batch {
    /// One result per call, in call order.
    results: Vec<Content>,
    writes: StateWrites,
    custom: Customs,
    terminate: bool,
}

enum Plan {
    Done(ToolCall, ToolOutcome),
    Run(ToolCall, Tool),
}

enum BatchOutcome {
    Done(Batch),
    Suspended { kind: String, data: Value },
}

/// How one call ended: with a result for the batch, or suspended
/// ([`ToolFailure::Suspended`]), which holds the batch back.
enum Ran {
    Done(usize, ToolResult, CallWrites),
    Suspended { kind: String, data: Value },
}

/// What the calls run so far left: their results, and the first suspension.
#[derive(Default)]
struct Settled {
    done: Vec<Option<(ToolResult, CallWrites)>>,
    suspended: Option<(String, Value)>,
}

impl Settled {
    fn take(&mut self, ran: Ran) {
        match ran {
            Ran::Done(i, r, w) => self.done[i] = Some((r, w)),
            Ran::Suspended { kind, data } => {
                self.suspended.get_or_insert((kind, data));
            }
        }
    }
}

/// Runs the `ToolCall` hooks in call order, then the calls that resolve to a tool (in parallel, except
/// sequential tools), each followed by its `ToolResult` hooks. A call that ends
/// [`ToolFailure::Suspended`] lets the calls running beside it finish, starts no later one,
/// and suspends the batch.
async fn run_tools(
    shared: &Arc<Shared>,
    live: &Live,
    cx: &HookCx,
    turn: &str,
    calls: &[ToolCall],
    tools: &[Tool],
) -> BatchOutcome {
    let mut plans = Vec::with_capacity(calls.len());
    for call in calls {
        let e = shared
            .hooks
            .run(hook::ToolCall::new(call.clone()), cx)
            .await;
        let mut c = e.call;
        c.id = call.id.clone();
        plans.push(resolve(c, tools));
    }

    let mut settled = Settled {
        done: (0..calls.len()).map(|_| None).collect(),
        suspended: None,
    };
    let mut group = Vec::new();
    for (i, p) in plans.iter().enumerate() {
        match p {
            Plan::Done(call, r) => {
                let r = finish(shared, cx, turn, call, r.clone(), 0, &[], &[]).await;
                settled.done[i] = Some((r, CallWrites::default()));
            }
            Plan::Run(call, tool) => {
                if tool.is_sequential() {
                    for ran in futures_util::future::join_all(group.drain(..)).await {
                        settled.take(ran);
                    }
                    // A suspended call holds the batch: no call starts after it.
                    if settled.suspended.is_some() {
                        break;
                    }
                    let ran = run_one(shared, live, cx, turn, i, call, tool).await;
                    settled.take(ran);
                    if settled.suspended.is_some() {
                        break;
                    }
                } else {
                    group.push(run_one(shared, live, cx, turn, i, call, tool));
                }
            }
        }
    }
    for ran in futures_util::future::join_all(group).await {
        settled.take(ran);
    }
    if let Some((kind, data)) = settled.suspended {
        return BatchOutcome::Suspended { kind, data };
    }
    let done = settled.done;

    let mut batch = Batch {
        results: Vec::with_capacity(calls.len()),
        writes: Vec::new(),
        custom: Vec::new(),
        terminate: false,
    };
    for (call, d) in calls.iter().zip(done) {
        let (r, w) = d.expect("every planned call has a result");
        batch.terminate |= r.terminate;
        batch.writes.extend(w.state);
        batch.custom.extend(w.custom);
        batch.results.push(Content::ToolResult {
            call_id: call.id.clone(),
            output: r.output,
            is_error: r.is_error,
            media: r.media,
        });
    }
    BatchOutcome::Done(batch)
}

/// The tool a call names (deferred tools included), and a JSON object input.
fn resolve(call: ToolCall, tools: &[Tool]) -> Plan {
    let Some(tool) = tools.iter().find(|t| t.name() == call.name) else {
        let known = tools.iter().map(|t| t.name().to_string()).collect();
        return Plan::Done(call, Err(ToolFailure::Unknown { known }));
    };
    if !call.input.is_object() {
        return Plan::Done(call, Err(ToolFailure::InvalidInput { error: None }));
    }
    Plan::Run(call, tool.clone())
}

async fn run_one(
    shared: &Arc<Shared>,
    live: &Live,
    cx: &HookCx,
    turn: &str,
    i: usize,
    call: &ToolCall,
    tool: &Tool,
) -> Ran {
    let writes: Writes = Arc::default();
    let custom: Writes = Arc::default();
    let waited: Arc<std::sync::atomic::AtomicU64> = Arc::default();
    let tcx = ToolCx {
        call_id: call.id.clone(),
        session: shared.id.clone(),
        abort: cx.abort.clone(),
        state: live.state.clone(),
        writes: writes.clone(),
        custom: custom.clone(),
        env: shared.env().clone(),
        runtime: Runtime::from_inner(shared.rt.clone()),
        agent: shared.agent.clone(),
        lineage: shared.lineage().cloned(),
        turn: Some(turn.to_string()),
        message_entry: cx.last_message_entry.clone(),
        runner: shared.runner.clone(),
        hooks: Some(cx.clone()),
        waited: waited.clone(),
        log: {
            let events = shared.events.clone();
            let (turn, call_id) = (turn.to_string(), call.id.clone());
            Arc::new(move |text| {
                let _ = events.send(Event::ActionLog {
                    turn: turn.clone(),
                    call_id: call_id.clone(),
                    text,
                });
            })
        },
    };
    shared
        .emit(
            cx,
            Event::ActionStarted {
                turn: turn.into(),
                call_id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
            },
        )
        .await;
    let started = std::time::Instant::now();
    let abort = cx.abort.clone();
    let grace = shared.agent.abort_grace;
    let r = tokio::select! {
        r = AssertUnwindSafe(crate::runner::run(shared.runner.as_ref(), call, tool, tcx)).catch_unwind() => {
            r.unwrap_or_else(|payload| {
                Err(ToolFailure::Panicked {
                    message: crate::hooks::panic_message(payload.as_ref()),
                })
            })
        }
        // With a grace period set, a tool that doesn't stop when the turn is aborted doesn't
        // hold the turn.
        _ = async {
            match grace {
                Some(grace) => {
                    abort.aborted().await;
                    tokio::time::sleep(grace).await;
                }
                None => std::future::pending().await,
            }
        } => Err(ToolFailure::Interrupted),
    };
    // Unsettled: nothing it wrote is kept, and its result hooks wait for the call to settle.
    if let Err(ToolFailure::Suspended { kind, data }) = r {
        return Ran::Suspended { kind, data };
    }
    // How long it ran: not the time its hooks took to answer, such as a person approving.
    let ran_ms = (started.elapsed().as_millis() as u64)
        .saturating_sub(waited.load(std::sync::atomic::Ordering::Relaxed));
    // Reported as the call ends, so a UI has them with its result; saved with the batch.
    let custom: Customs = std::mem::take(&mut *custom.lock().unwrap())
        .into_iter()
        .map(|(kind, data)| (new_id(), kind, data))
        .collect();
    let state_writes: StateWrites = std::mem::take(&mut *writes.lock().unwrap());
    emit_custom(shared, cx, turn, Some(&call.id), custom.clone(), false).await;
    let custom_view: Vec<(String, Value)> = custom
        .iter()
        .map(|(_, kind, data)| (kind.clone(), data.clone()))
        .collect();
    let r = finish(
        shared,
        cx,
        turn,
        call,
        r,
        ran_ms,
        &state_writes,
        &custom_view,
    )
    .await;
    let w = CallWrites {
        state: state_writes,
        custom,
    };
    Ran::Done(i, r, w)
}

/// Runs the `ToolResult` hooks for one call and reports what the model will read. A failure
/// no hook answered is an error result with no text.
#[allow(clippy::too_many_arguments)]
async fn finish(
    shared: &Shared,
    cx: &HookCx,
    turn: &str,
    call: &ToolCall,
    result: ToolOutcome,
    ran_ms: u64,
    state_writes: &[(String, Value)],
    custom: &[(String, Value)],
) -> ToolResult {
    let outcome = result.clone();
    let e = hook::ToolResult {
        call: call.clone(),
        result,
        state_writes: state_writes.to_vec(),
        custom: custom.to_vec(),
    };
    let r = shared
        .hooks
        .run(e, cx)
        .await
        .result
        .unwrap_or_else(|_| ToolResult::error(""));
    shared
        .emit(
            cx,
            Event::ActionResult {
                turn: turn.into(),
                call_id: call.id.clone(),
                name: call.name.clone(),
                outcome,
                sent: r.clone(),
                duration_ms: ran_ms,
            },
        )
        .await;
    r
}

enum UnfinishedOutcome {
    None,
    Completed { terminate: bool },
    Suspended { kind: String, data: Value },
}

/// Resolves calls the context ends with and no result, through `hook::UnfinishedCalls` (which
/// defaults to [`ToolFailure::Interrupted`]).
async fn handle_unfinished(
    shared: &Arc<Shared>,
    live: &mut Live,
    turn: &str,
    abort: &Abort,
) -> Result<UnfinishedOutcome, Stop> {
    let calls = live.unanswered();
    if calls.is_empty() {
        return Ok(UnfinishedOutcome::None);
    }
    let cx = shared.cx(live, Some(turn), None, abort);
    let decision = shared
        .hooks
        .run(
            hook::UnfinishedCalls {
                calls: calls.clone(),
                tools: shared.agent.tools.clone(),
            },
            &cx,
        )
        .await;
    flush_turn(shared, live, turn, abort).await?;
    match decision {
        UnfinishedDecision::Interrupt => {
            let cx = shared.cx(live, Some(turn), None, abort);
            let mut results = Vec::with_capacity(calls.len());
            for call in &calls {
                let r = finish(
                    shared,
                    &cx,
                    turn,
                    call,
                    Err(ToolFailure::Interrupted),
                    0,
                    &[],
                    &[],
                )
                .await;
                results.push(Content::ToolResult {
                    call_id: call.id.clone(),
                    output: r.output,
                    is_error: r.is_error,
                    media: r.media,
                });
            }
            let batch = Batch {
                results,
                writes: Vec::new(),
                custom: Vec::new(),
                terminate: false,
            };
            commit(shared, live, &cx, turn, batch).await?;
            Ok(UnfinishedOutcome::Completed { terminate: false })
        }
        UnfinishedDecision::Continue(tools) => {
            let mut cx = shared.cx(live, Some(turn), None, abort);
            cx.tools = Arc::from(tools.as_slice());
            match run_tools(shared, live, &cx, turn, &calls, &tools).await {
                BatchOutcome::Done(batch) => {
                    let terminate = batch.terminate;
                    commit(shared, live, &cx, turn, batch).await?;
                    Ok(UnfinishedOutcome::Completed { terminate })
                }
                BatchOutcome::Suspended { kind, data } => {
                    Ok(UnfinishedOutcome::Suspended { kind, data })
                }
            }
        }
    }
}

/// Records a finished tool batch with its state writes.
async fn commit(
    shared: &Shared,
    live: &mut Live,
    cx: &HookCx,
    turn: &str,
    batch: Batch,
) -> Result<(), StoreError> {
    let Batch {
        results,
        writes,
        custom,
        ..
    } = batch;
    let message = Message::new(Role::Tool, results);
    let mut records = vec![(
        new_id(),
        Record::Message {
            message: message.clone(),
        },
    )];
    records.extend(
        writes
            .into_iter()
            .map(|(key, value)| (new_id(), Record::State { key, value })),
    );
    records.extend(
        custom
            .into_iter()
            .map(|(id, kind, data)| (id, Record::Custom { kind, data })),
    );
    let entry = append_as(shared, live, records).await?.remove(0);
    let event = Event::MessageAppended {
        turn: turn.into(),
        entry,
        message,
        call: None,
    };
    shared.emit_at(cx, event, live.leaf.clone()).await;
    Ok(())
}

/// Emits [`Event::Custom`] for custom records: a tool's (`call_id`) before they are stored,
/// a hook's once they are (`stored`), moving the watched leaf to each as it is told.
async fn emit_custom(
    shared: &Shared,
    cx: &HookCx,
    turn: &str,
    call_id: Option<&str>,
    custom: Customs,
    stored: bool,
) {
    for (entry, kind, data) in custom {
        let leaf = stored.then(|| entry.clone());
        let event = Event::Custom {
            turn: turn.into(),
            entry,
            call_id: call_id.map(str::to_string),
            kind,
            data,
        };
        match leaf {
            Some(leaf) => shared.emit_at(cx, event, Some(leaf)).await,
            None => shared.emit(cx, event).await,
        }
    }
}

/// Appends records in order, chaining tree records onto the current leaf.
pub(crate) async fn append(
    shared: &Shared,
    live: &mut Live,
    records: Vec<Record>,
) -> Result<Vec<String>, StoreError> {
    append_as(
        shared,
        live,
        records.into_iter().map(|r| (new_id(), r)).collect(),
    )
    .await
}

/// As [`append`], with each record's entry id chosen beforehand: a tool's custom records are
/// reported before they are stored.
async fn append_as(
    shared: &Shared,
    live: &mut Live,
    records: Vec<(String, Record)>,
) -> Result<Vec<String>, StoreError> {
    if records.is_empty() {
        return Ok(Vec::new());
    }
    // Chained here, applied only once stored: the context never holds an entry the store may not.
    let mut leaf = live.leaf.clone();
    let mut entries = Vec::with_capacity(records.len());
    for (id, record) in records {
        let meta = record.is_meta();
        let e = Entry {
            id,
            parent_id: if meta { None } else { leaf.clone() },
            ts: now_ms(),
            record,
        };
        if !meta {
            leaf = Some(e.id.clone());
        }
        entries.push(e);
    }
    let wrote_header = match shared.store(&entries).await {
        Ok(wrote) => wrote,
        Err(e) => {
            // Some of the batch may be stored: the session reads the store again before its next job.
            shared.mark_stale();
            return Err(e);
        }
    };
    if wrote_header {
        live.entry_count += 1;
    }
    for e in &entries {
        live.apply(e);
    }
    shared.publish_status(live);
    Ok(entries.into_iter().map(|e| e.id).collect())
}

/// Applies what hooks asked for (state, custom records, notes) and runs a compaction one asked
/// for. Called only where no tool batch is open. Compactions asked for while compacting are
/// dropped.
pub(crate) async fn flush(
    shared: &Arc<Shared>,
    live: &mut Live,
    turn: Option<&str>,
    abort: &Abort,
) -> Result<(), Error> {
    match flush_inner(shared, live, turn, abort).await {
        Ok(()) => Ok(()),
        Err(Stop::Failed(e)) => Err(e),
        Err(Stop::Aborted) => Err(Error::Aborted),
        Err(Stop::Suspended { .. }) => Ok(()),
    }
}

async fn flush_turn(
    shared: &Arc<Shared>,
    live: &mut Live,
    turn: &str,
    abort: &Abort,
) -> Result<(), Stop> {
    flush_inner(shared, live, Some(turn), abort).await
}

async fn flush_inner(
    shared: &Arc<Shared>,
    live: &mut Live,
    turn: Option<&str>,
    abort: &Abort,
) -> Result<(), Stop> {
    for pass in 0..2 {
        let ops = std::mem::take(&mut *shared.ops.lock().unwrap());
        let mut records: Vec<(String, Record)> = ops
            .writes
            .into_iter()
            .map(|(key, value)| (new_id(), Record::State { key, value }))
            .collect();
        let custom: Customs = ops
            .custom
            .into_iter()
            .map(|(kind, data)| (new_id(), kind, data))
            .collect();
        records.extend(
            custom
                .iter()
                .cloned()
                .map(|(id, kind, data)| (id, Record::Custom { kind, data })),
        );
        let notes: Vec<(String, Message)> = ops
            .notes
            .into_iter()
            .map(|t| (new_id(), Message::system_note(t)))
            .collect();
        records.extend(
            notes
                .iter()
                .cloned()
                .map(|(id, message)| (id, Record::Message { message })),
        );
        append_as(shared, live, records).await?;
        if !custom.is_empty() || !notes.is_empty() {
            let cx = shared.cx(live, turn, None, abort);
            let t = turn.unwrap_or_default();
            // Each event moves the watched leaf to its own entry: the next one is not told yet.
            emit_custom(shared, &cx, t, None, custom, true).await;
            for (entry, message) in notes {
                let leaf = Some(entry.clone());
                let event = Event::MessageAppended {
                    turn: t.into(),
                    entry,
                    message,
                    call: None,
                };
                shared.emit_at(&cx, event, leaf).await;
            }
        }
        if let Some(stopped) = ops.stop
            && turn.is_some()
        {
            return Err(Stop::Failed(Error::Stopped(stopped)));
        }
        if let Some((kind, data)) = ops.suspend
            && turn.is_some()
        {
            return Err(Stop::Suspended { kind, data });
        }
        match ops.compact {
            Some((compactor, focus)) if pass == 0 => {
                compact(shared, live, compactor, focus, turn, abort).await?;
            }
            _ => break,
        }
    }
    Ok(())
}

/// Summarises the context before the recent window: plans the cut, runs `BeforeCompact`, asks
/// the compactor (unless a hook gave a summary), records the compaction and runs `Compacted`.
pub(crate) async fn compact(
    shared: &Arc<Shared>,
    live: &mut Live,
    compactor: Arc<dyn Compactor>,
    focus: Option<String>,
    turn: Option<&str>,
    abort: &Abort,
) -> Result<CompactReport, Error> {
    let Some(model) = shared.model(live) else {
        return Err(Error::NoModel);
    };
    let system = shared.agent.instructions.clone();
    let prompt = shared.prompt_tokens(&system, &[]);
    let tokens_before = live.estimate(shared.estimator(), prompt);
    let mut report = CompactReport {
        summarized: false,
        tokens_before,
        tokens_after: tokens_before,
    };
    let keep = compactor.keep_recent_tokens(live.messages_tokens(shared.estimator()));
    let Some(cut) = live.cut_point(shared.estimator(), keep) else {
        return Ok(report);
    };
    let plan = CompactPlan {
        messages: live.messages[..cut].to_vec(),
        previous_summary: live.summary.clone(),
        first_kept: live.ids[cut].clone(),
        tokens_before,
        focus,
    };
    let cx = shared.cx(live, turn, None, abort);
    let first_kept = plan.first_kept.clone();
    let (first_kept, summary) = match shared.hooks.run(hook::BeforeCompact { plan }, &cx).await {
        CompactDecision::Cancel => return Ok(report),
        CompactDecision::Summary(s) => (first_kept, s),
        CompactDecision::Proceed(e) => {
            let plan = e.plan;
            if !live
                .ids
                .iter()
                .any(|id| !id.is_empty() && *id == plan.first_kept)
            {
                return Err(Error::Compaction(CompactionError::NoMessage(
                    plan.first_kept,
                )));
            }
            let ccx = CompactCx {
                provider: shared.rt.provider.clone(),
                model,
                abort: abort.clone(),
                custom: Default::default(),
            };
            let result = compactor.summarize(&plan, &ccx).await;
            // A failed summary exits before the next hook flush. Persist its records here too.
            let custom = ccx.custom.into_inner().unwrap();
            if !custom.is_empty() {
                let records = custom
                    .iter()
                    .cloned()
                    .map(|(kind, data)| Record::Custom { kind, data })
                    .collect();
                let ids = append(shared, live, records).await?;
                let events = ids
                    .into_iter()
                    .zip(custom)
                    .map(|(id, (kind, data))| (id, kind, data))
                    .collect();
                let cx = shared.cx(live, turn, None, abort);
                emit_custom(shared, &cx, turn.unwrap_or_default(), None, events, true).await;
            }
            (plan.first_kept, result.map_err(Error::Compaction)?)
        }
    };
    let entry = append(
        shared,
        live,
        vec![Record::Compaction {
            summary: summary.clone(),
            first_kept: first_kept.clone(),
            tokens_before,
            details: None,
        }],
    )
    .await?
    .remove(0);
    report.summarized = true;
    report.tokens_after = live.estimate(shared.estimator(), prompt);
    let cx = shared.cx(live, turn, None, abort);
    shared
        .hooks
        .run(
            hook::Compacted {
                summary,
                first_kept,
                tokens_before,
                tokens_after: report.tokens_after,
            },
            &cx,
        )
        .await;
    let event = Event::Compacted {
        turn: turn.unwrap_or_default().into(),
        entry,
        tokens_before,
        tokens_after: report.tokens_after,
    };
    shared.emit_at(&cx, event, live.leaf.clone()).await;
    Ok(report)
}
