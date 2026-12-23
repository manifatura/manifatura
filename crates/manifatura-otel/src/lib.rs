//! OpenTelemetry GenAI tracing and metrics for [`manifatura_core`], built purely on public
//! [`Hooks`] and [`Event`]s.
//!
//! Attach [`OtelHooks::hooks`] to [`Runtime::builder`](manifatura_core::Runtime::builder) so
//! every session and child session in the runtime shares one span hierarchy:
//!
//! ```no_run
//! use manifatura_otel::OtelHooks;
//!
//! let tracer = opentelemetry::global::tracer("my-agent");
//! let otel = OtelHooks::new(tracer);
//! let hooks = otel.hooks();
//! # let _ = hooks;
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use manifatura_core::{
    Error, Event, HookCx, Hooks, Origin, SessionId, StopReason, ToolFailure, TurnStatus, Usage,
    hook,
};
use opentelemetry::metrics::{Counter, Histogram, Meter};
use opentelemetry::trace::{Span, SpanContext, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue};

const DEFAULT_MAX_CONTENT_BYTES: usize = 16 * 1024;

/// Optional OpenTelemetry GenAI metrics recorded alongside spans.
struct Metrics {
    token_usage: Histogram<u64>,
    operation_duration: Histogram<f64>,
    tool_duration: Histogram<f64>,
    errors: Counter<u64>,
}

impl Metrics {
    fn new(meter: &Meter) -> Self {
        let token_usage = meter
            .u64_histogram("gen_ai.client.token.usage")
            .with_unit("{token}")
            .with_description("Number of input and output tokens used per model call.")
            .build();
        let operation_duration = meter
            .f64_histogram("gen_ai.client.operation.duration")
            .with_unit("s")
            .with_description("Duration of GenAI model call operations in seconds.")
            .build();
        let tool_duration = meter
            .f64_histogram("manifatura.tool.duration")
            .with_unit("s")
            .with_description("Duration of tool call executions in seconds.")
            .build();
        let errors = meter
            .u64_counter("manifatura.errors")
            .with_description("Count of model and tool errors.")
            .build();
        Self {
            token_usage,
            operation_duration,
            tool_duration,
            errors,
        }
    }
}

struct ActiveTurn<S> {
    span: S,
    cx: Context,
}

struct ActiveStep<S> {
    span: S,
    model: String,
    started: Instant,
}

struct ActiveTool<S> {
    span: S,
    cx: Context,
    turn: String,
    name: String,
    started: Instant,
}

struct State<S> {
    /// What the app set as each session's parent ([`OtelHooks::parent`]), with the guard that
    /// set it.
    parents: HashMap<SessionId, (u64, Context)>,
    next_parent: u64,
    /// Keyed by `(session_id, turn_id)`.
    turns: HashMap<(SessionId, String), ActiveTurn<S>>,
    /// Most recent active turn context per session (used to link `Origin::App` child sessions).
    latest_turn: HashMap<SessionId, Context>,
    /// Keyed by `(session_id, turn_id, step)`.
    steps: HashMap<(SessionId, String, usize), ActiveStep<S>>,
    /// Keyed by `(session_id, call_id)`.
    tools: HashMap<(SessionId, String), ActiveTool<S>>,
}

impl<S> Default for State<S> {
    fn default() -> Self {
        Self {
            parents: HashMap::new(),
            next_parent: 0,
            turns: HashMap::new(),
            latest_turn: HashMap::new(),
            steps: HashMap::new(),
            tools: HashMap::new(),
        }
    }
}

/// Keeps a session's parent span set ([`OtelHooks::parent`]) until it is dropped.
#[must_use = "the parent is unset when the guard is dropped"]
pub struct ParentGuard(Option<Box<dyn FnOnce() + Send + Sync>>);

impl fmt::Debug for ParentGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ParentGuard")
    }
}

impl Drop for ParentGuard {
    fn drop(&mut self) {
        if let Some(unset) = self.0.take() {
            unset();
        }
    }
}

/// Composable OpenTelemetry GenAI [`Hooks`] builder.
///
/// Generic over any [`opentelemetry::trace::Tracer`] so apps can plug in any OTel exporter
/// (OTLP, Jaeger, Datadog, Honeycomb, or `InMemorySpanExporter` in tests) without vendor lock-in.
pub struct OtelHooks<T>
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    tracer: Arc<T>,
    metrics: Option<Arc<Metrics>>,
    record_content: bool,
    max_content_bytes: usize,
    state: Arc<Mutex<State<T::Span>>>,
}

impl<T> Clone for OtelHooks<T>
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    fn clone(&self) -> Self {
        Self {
            tracer: self.tracer.clone(),
            metrics: self.metrics.clone(),
            record_content: self.record_content,
            max_content_bytes: self.max_content_bytes,
            state: self.state.clone(),
        }
    }
}

impl<T> fmt::Debug for OtelHooks<T>
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OtelHooks")
            .field("has_metrics", &self.metrics.is_some())
            .field("record_content", &self.record_content)
            .field("max_content_bytes", &self.max_content_bytes)
            .finish_non_exhaustive()
    }
}

impl<T> OtelHooks<T>
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    /// Creates an OpenTelemetry hooks builder backed by `tracer`.
    ///
    /// By default, prompts, model outputs, and tool arguments/results are **not** attached as
    /// span attributes (`record_content = false`).
    pub fn new(tracer: T) -> Self {
        Self {
            tracer: Arc::new(tracer),
            metrics: None,
            record_content: false,
            max_content_bytes: DEFAULT_MAX_CONTENT_BYTES,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Enables GenAI token usage, duration, and error metrics using `meter`.
    pub fn with_meter(mut self, meter: &Meter) -> Self {
        self.metrics = Some(Arc::new(Metrics::new(meter)));
        self
    }

    /// Controls whether prompts, model responses, and tool arguments/results are attached as
    /// span attributes. Off (`false`) by default to avoid leaking sensitive data.
    pub fn record_content(mut self, enabled: bool) -> Self {
        self.record_content = enabled;
        self
    }

    /// Maximum byte length for content attributes when [`record_content`](Self::record_content)
    /// is enabled (default: 16 KiB).
    pub fn max_content_bytes(mut self, bytes: usize) -> Self {
        self.max_content_bytes = bytes;
        self
    }

    /// Puts the turns `session` starts while the guard lives under `cx`, such as the span of the
    /// HTTP request they answer. Sessions it starts follow it.
    ///
    /// A session runs its turns on a task of its own, where the caller's current context is not
    /// set, so without this a turn starts a trace of its own. Only the start of a turn reads the
    /// parent: keep the guard until the turn is done, or at least started. Setting a session's
    /// parent again replaces the earlier one.
    ///
    /// ```no_run
    /// # async fn demo<T>(otel: manifatura_otel::OtelHooks<T>, session: manifatura_core::Session)
    /// # -> Result<(), manifatura_core::Error>
    /// # where T: opentelemetry::trace::Tracer + Send + Sync + 'static, T::Span: Send + Sync {
    /// let _parent = otel.parent(session.id(), opentelemetry::Context::current());
    /// session.prompt("Where is my order?").await?.wait().await?;
    /// # Ok(()) }
    /// ```
    pub fn parent(&self, session: &SessionId, cx: Context) -> ParentGuard {
        let mut state = self.state.lock().unwrap();
        let id = state.next_parent;
        state.next_parent += 1;
        state.parents.insert(session.clone(), (id, cx));
        drop(state);
        let (state, session) = (self.state.clone(), session.clone());
        ParentGuard(Some(Box::new(move || {
            let mut state = state.lock().unwrap();
            if state.parents.get(&session).is_some_and(|(i, _)| *i == id) {
                state.parents.remove(&session);
            }
        })))
    }

    /// Builds the [`Hooks`] bundle to attach to a [`Runtime`](manifatura_core::Runtime) or
    /// [`Agent`](manifatura_core::Agent).
    ///
    /// Attaching it at `Runtime::builder().hooks(otel.hooks())` instruments every session and
    /// links nested child sessions automatically via [`HookCx::lineage`].
    pub fn hooks(&self) -> Hooks {
        let o_event = self.clone();
        let o_req = self.clone();
        let o_resp = self.clone();
        let o_err = self.clone();
        let o_call = self.clone();
        let o_res = self.clone();

        Hooks::new()
            .on(move |ev: Event, cx: HookCx| {
                let otel = o_event.clone();
                async move {
                    match ev {
                        Event::TurnStarted { turn } => otel.on_turn_started(&turn, &cx),
                        Event::TurnCompleted {
                            turn,
                            result,
                            usage,
                        } => otel.on_turn_completed(&turn, &result, &usage, &cx),
                        _ => {}
                    }
                }
            })
            .on(move |e: hook::Request, cx: HookCx| {
                let otel = o_req.clone();
                async move {
                    otel.on_request(&e, &cx);
                    e
                }
            })
            .on(move |e: hook::Response, cx: HookCx| {
                let otel = o_resp.clone();
                async move {
                    otel.on_response(&e, &cx);
                    e
                }
            })
            .on(move |e: hook::ModelError, cx: HookCx| {
                let otel = o_err.clone();
                async move {
                    otel.on_model_error(&e, &cx);
                    hook::Recover::Fail
                }
            })
            .on(move |e: hook::ToolCall, cx: HookCx| {
                let otel = o_call.clone();
                async move {
                    otel.on_tool_call(&e, &cx);
                    e
                }
            })
            .on(move |e: hook::ToolResult, cx: HookCx| {
                let otel = o_res.clone();
                async move {
                    otel.on_tool_result(&e, &cx);
                    e
                }
            })
    }

    fn parent_context(&self, state: &State<T::Span>, cx: &HookCx) -> Context {
        if let Some((_, parent)) = state.parents.get(cx.session_id()) {
            return parent.clone();
        }
        if let Some(lineage) = cx.lineage() {
            if let Origin::Tool { call } = &lineage.origin
                && let Some(tool) = state.tools.get(&(lineage.parent.clone(), call.clone()))
            {
                return tool.cx.clone();
            }
            if let Some(parent_turn) = &lineage.turn
                && let Some(turn) = state
                    .turns
                    .get(&(lineage.parent.clone(), parent_turn.clone()))
            {
                return turn.cx.clone();
            }
            if let Some(parent_cx) = state.latest_turn.get(&lineage.parent) {
                return parent_cx.clone();
            }
            // A parent that runs no turns, such as a workflow's coordinator.
            for id in [&lineage.parent, &lineage.root] {
                if let Some((_, parent)) = state.parents.get(id) {
                    return parent.clone();
                }
            }
        }
        Context::current()
    }

    fn turn_context(&self, state: &State<T::Span>, cx: &HookCx) -> Context {
        if let Some(turn) = cx.turn_id()
            && let Some(active) = state
                .turns
                .get(&(cx.session_id().clone(), turn.to_string()))
        {
            return active.cx.clone();
        }
        Context::current()
    }

    fn on_turn_started(&self, turn: &str, cx: &HookCx) {
        let mut state = self.state.lock().unwrap();
        let parent_cx = self.parent_context(&state, cx);

        let mut attrs = vec![
            KeyValue::new("gen_ai.operation.name", "invoke_agent"),
            KeyValue::new(
                "gen_ai.conversation.id",
                cx.session_id().as_str().to_string(),
            ),
            KeyValue::new("manifatura.turn.id", turn.to_string()),
        ];
        if let Some(lineage) = cx.lineage() {
            attrs.push(KeyValue::new(
                "manifatura.lineage.root",
                lineage.root.as_str().to_string(),
            ));
            attrs.push(KeyValue::new(
                "manifatura.lineage.parent",
                lineage.parent.as_str().to_string(),
            ));
            attrs.push(KeyValue::new(
                "manifatura.lineage.depth",
                lineage.depth as i64,
            ));
        }

        let span = self
            .tracer
            .span_builder("invoke_agent")
            .with_kind(SpanKind::Internal)
            .with_attributes(attrs)
            .start_with_context(self.tracer.as_ref(), &parent_cx);
        let span_cx = parent_cx.with_remote_span_context(remote_context(&span));
        state
            .latest_turn
            .insert(cx.session_id().clone(), span_cx.clone());
        state.turns.insert(
            (cx.session_id().clone(), turn.to_string()),
            ActiveTurn { span, cx: span_cx },
        );
    }

    fn on_turn_completed(
        &self,
        turn: &str,
        result: &Result<TurnStatus, Error>,
        usage: &Usage,
        cx: &HookCx,
    ) {
        let mut state = self.state.lock().unwrap();
        let sid = cx.session_id();

        // Close any leftover step or tool spans belonging to this turn (e.g. on abort/suspend).
        let leftover_steps: Vec<_> = state
            .steps
            .keys()
            .filter(|(s, t, _)| s == sid && t == turn)
            .cloned()
            .collect();
        for key in leftover_steps {
            if let Some(mut step) = state.steps.remove(&key) {
                match result {
                    // Someone stopped it: no failure of the model's.
                    Err(Error::Aborted) => step.span.set_attribute(KeyValue::new(
                        "gen_ai.response.finish_reasons",
                        stop_reason_str(&StopReason::Aborted),
                    )),
                    Err(err) => step.span.set_status(Status::error(err.to_string())),
                    Ok(_) => {}
                }
                step.span.end();
            }
        }

        let leftover_tools: Vec<_> = state
            .tools
            .iter()
            .filter(|((s, _), t)| s == sid && t.turn == turn)
            .map(|(k, _)| k.clone())
            .collect();
        for key in leftover_tools {
            if let Some(mut tool) = state.tools.remove(&key) {
                match result {
                    Ok(TurnStatus::Suspended { kind, .. }) => {
                        tool.span
                            .set_attribute(KeyValue::new("manifatura.tool.decision", "suspended"));
                        tool.span
                            .set_attribute(KeyValue::new("manifatura.suspend.kind", kind.clone()));
                    }
                    Err(Error::Aborted) => tool
                        .span
                        .set_attribute(KeyValue::new("manifatura.tool.decision", "aborted")),
                    Err(err) => {
                        tool.span.set_status(Status::error(err.to_string()));
                    }
                    _ => {}
                }
                tool.span.end();
            }
        }

        if let Some(mut active) = state.turns.remove(&(sid.clone(), turn.to_string())) {
            set_usage(&mut active.span, usage);
            match result {
                Ok(TurnStatus::Completed) => {
                    active
                        .span
                        .set_attribute(KeyValue::new("manifatura.turn.status", "completed"));
                }
                Ok(TurnStatus::Suspended { kind, .. }) => {
                    active
                        .span
                        .set_attribute(KeyValue::new("manifatura.turn.status", "suspended"));
                    active
                        .span
                        .set_attribute(KeyValue::new("manifatura.suspend.kind", kind.clone()));
                }
                Ok(_) => {
                    active
                        .span
                        .set_attribute(KeyValue::new("manifatura.turn.status", "completed"));
                }
                Err(Error::Aborted) => {
                    active
                        .span
                        .set_attribute(KeyValue::new("manifatura.turn.status", "aborted"));
                }
                Err(err) => {
                    active
                        .span
                        .set_attribute(KeyValue::new("manifatura.turn.status", "error"));
                    active.span.set_status(Status::error(err.to_string()));
                }
            }
            active.span.end();
        }
        if !state.turns.keys().any(|(s, _)| s == sid) {
            state.latest_turn.remove(sid);
        }
    }

    fn on_request(&self, e: &hook::Request, cx: &HookCx) {
        let Some(turn) = cx.turn_id() else { return };
        let Some(step) = cx.step() else { return };
        let mut state = self.state.lock().unwrap();
        let parent_cx = self.turn_context(&state, cx);

        let model = e.request.model.clone();
        let mut attrs = vec![
            KeyValue::new("gen_ai.operation.name", "chat"),
            KeyValue::new("gen_ai.request.model", model.clone()),
            KeyValue::new("manifatura.step", step as i64),
        ];
        if let Some(max) = e.request.max_tokens {
            attrs.push(KeyValue::new("gen_ai.request.max_tokens", max as i64));
        }
        if self.record_content {
            if !e.request.system.is_empty() {
                attrs.push(KeyValue::new(
                    "gen_ai.system_instructions",
                    truncate(&e.request.system, self.max_content_bytes),
                ));
            }
            if let Ok(json) = serde_json::to_string(&e.request.messages) {
                attrs.push(KeyValue::new(
                    "gen_ai.input.messages",
                    truncate(&json, self.max_content_bytes),
                ));
            }
        }

        let span = self
            .tracer
            .span_builder(format!("chat {model}"))
            .with_kind(SpanKind::Client)
            .with_attributes(attrs)
            .start_with_context(self.tracer.as_ref(), &parent_cx);

        let key = (cx.session_id().clone(), turn.to_string(), step);
        if let Some(mut prev) = state.steps.insert(
            key,
            ActiveStep {
                span,
                model,
                started: Instant::now(),
            },
        ) {
            prev.span.end();
        }
    }

    fn on_response(&self, e: &hook::Response, cx: &HookCx) {
        let Some(turn) = cx.turn_id() else { return };
        let Some(step) = cx.step() else { return };
        let key = (cx.session_id().clone(), turn.to_string(), step);
        let active = self.state.lock().unwrap().steps.remove(&key);
        let Some(mut active) = active else { return };

        let elapsed = active.started.elapsed().as_secs_f64();
        set_usage(&mut active.span, &e.usage);
        active.span.set_attribute(KeyValue::new(
            "gen_ai.response.finish_reasons",
            stop_reason_str(&e.stop).to_string(),
        ));
        if self.record_content
            && let Ok(json) = serde_json::to_string(&e.message)
        {
            active.span.set_attribute(KeyValue::new(
                "gen_ai.output.messages",
                truncate(&json, self.max_content_bytes),
            ));
        }
        active.span.end();

        if let Some(m) = &self.metrics {
            m.operation_duration.record(
                elapsed,
                &[
                    KeyValue::new("gen_ai.operation.name", "chat"),
                    KeyValue::new("gen_ai.request.model", active.model.clone()),
                ],
            );
            m.token_usage.record(
                input_tokens(&e.usage),
                &[
                    KeyValue::new("gen_ai.operation.name", "chat"),
                    KeyValue::new("gen_ai.request.model", active.model.clone()),
                    KeyValue::new("gen_ai.token.type", "input"),
                ],
            );
            m.token_usage.record(
                e.usage.output,
                &[
                    KeyValue::new("gen_ai.operation.name", "chat"),
                    KeyValue::new("gen_ai.request.model", active.model),
                    KeyValue::new("gen_ai.token.type", "output"),
                ],
            );
        }
    }

    fn on_model_error(&self, e: &hook::ModelError, cx: &HookCx) {
        let Some(turn) = cx.turn_id() else { return };
        let Some(step) = cx.step() else { return };
        let key = (cx.session_id().clone(), turn.to_string(), step);
        let active = self.state.lock().unwrap().steps.remove(&key);
        let err_type = format!("{:?}", e.error.kind);

        if let Some(mut active) = active {
            let elapsed = active.started.elapsed().as_secs_f64();
            active
                .span
                .set_attribute(KeyValue::new("error.type", err_type.clone()));
            active
                .span
                .set_attribute(KeyValue::new("manifatura.attempt", e.attempt as i64));
            active
                .span
                .set_status(Status::error(e.error.message.clone()));
            active.span.end();

            if let Some(m) = &self.metrics {
                m.operation_duration.record(
                    elapsed,
                    &[
                        KeyValue::new("gen_ai.operation.name", "chat"),
                        KeyValue::new("gen_ai.request.model", active.model),
                        KeyValue::new("error.type", err_type.clone()),
                    ],
                );
                m.errors.add(
                    1,
                    &[
                        KeyValue::new("gen_ai.operation.name", "chat"),
                        KeyValue::new("error.type", err_type),
                    ],
                );
            }
        } else if let Some(m) = &self.metrics {
            m.errors.add(
                1,
                &[
                    KeyValue::new("gen_ai.operation.name", "chat"),
                    KeyValue::new("error.type", err_type),
                ],
            );
        }
    }

    fn on_tool_call(&self, e: &hook::ToolCall, cx: &HookCx) {
        let Some(turn) = cx.turn_id() else { return };
        let mut state = self.state.lock().unwrap();
        let parent_cx = self.turn_context(&state, cx);

        let mut attrs = vec![
            KeyValue::new("gen_ai.operation.name", "execute_tool"),
            KeyValue::new("gen_ai.tool.name", e.call.name.clone()),
            KeyValue::new("gen_ai.tool.call.id", e.call.id.clone()),
        ];
        if self.record_content {
            attrs.push(KeyValue::new(
                "gen_ai.tool.call.arguments",
                truncate(&e.call.input.to_string(), self.max_content_bytes),
            ));
        }

        let span = self
            .tracer
            .span_builder(format!("execute_tool {}", e.call.name))
            .with_kind(SpanKind::Internal)
            .with_attributes(attrs)
            .start_with_context(self.tracer.as_ref(), &parent_cx);
        let span_cx = parent_cx.with_remote_span_context(remote_context(&span));
        let key = (cx.session_id().clone(), e.call.id.clone());
        if let Some(mut prev) = state.tools.insert(
            key,
            ActiveTool {
                span,
                cx: span_cx,
                turn: turn.to_string(),
                name: e.call.name.clone(),
                started: Instant::now(),
            },
        ) {
            prev.span.end();
        }
    }

    fn on_tool_result(&self, e: &hook::ToolResult, cx: &HookCx) {
        let key = (cx.session_id().clone(), e.call.id.clone());
        let active = self.state.lock().unwrap().tools.remove(&key);
        let Some(mut active) = active else { return };

        let elapsed = active.started.elapsed().as_secs_f64();
        let status_label = match &e.result {
            Ok(r) => {
                active
                    .span
                    .set_attribute(KeyValue::new("manifatura.tool.is_error", r.is_error));
                if r.is_error {
                    active.span.set_status(Status::error("tool returned error"));
                }
                if self.record_content {
                    active.span.set_attribute(KeyValue::new(
                        "gen_ai.tool.call.result",
                        truncate(&r.output, self.max_content_bytes),
                    ));
                }
                if r.is_error { "tool_error" } else { "ok" }
            }
            Err(failure) => {
                let kind = failure_kind(failure);
                active.span.set_attribute(KeyValue::new("error.type", kind));
                active.span.set_status(Status::error(failure.to_string()));
                if let Some(m) = &self.metrics {
                    m.errors.add(
                        1,
                        &[
                            KeyValue::new("gen_ai.operation.name", "execute_tool"),
                            KeyValue::new("error.type", kind),
                        ],
                    );
                }
                kind
            }
        };
        active.span.end();

        if let Some(m) = &self.metrics {
            m.tool_duration.record(
                elapsed,
                &[
                    KeyValue::new("gen_ai.tool.name", active.name),
                    KeyValue::new("manifatura.tool.status", status_label),
                ],
            );
        }
    }
}

/// All the input of a call, cached or not, as the GenAI conventions count it. [`Usage::input`]
/// leaves out what a prompt cache held.
fn input_tokens(usage: &Usage) -> u64 {
    usage.input + usage.cache_read + usage.cache_write
}

fn set_usage<S: Span>(span: &mut S, usage: &Usage) {
    let mut set = |key: &'static str, n: u64| span.set_attribute(KeyValue::new(key, n as i64));
    set("gen_ai.usage.input_tokens", input_tokens(usage));
    set("gen_ai.usage.output_tokens", usage.output);
    if usage.cache_read > 0 {
        set("gen_ai.usage.cache_read.input_tokens", usage.cache_read);
    }
    if usage.cache_write > 0 {
        set("gen_ai.usage.cache_write.input_tokens", usage.cache_write);
    }
}

fn remote_context<S: Span>(span: &S) -> SpanContext {
    let sc = span.span_context();
    SpanContext::new(
        sc.trace_id(),
        sc.span_id(),
        sc.trace_flags(),
        false,
        sc.trace_state().clone(),
    )
}

fn stop_reason_str(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::Stop => "stop",
        StopReason::ToolUse => "tool_calls",
        StopReason::Length => "length",
        StopReason::Aborted => "aborted",
        StopReason::Error(_) => "error",
        _ => "other",
    }
}

fn failure_kind(failure: &ToolFailure) -> &'static str {
    match failure {
        ToolFailure::Denied { .. } => "denied",
        ToolFailure::Interrupted => "interrupted",
        ToolFailure::Panicked { .. } => "panicked",
        ToolFailure::Unknown { .. } => "unknown_tool",
        ToolFailure::InvalidInput { .. } => "invalid_input",
        ToolFailure::Output { .. } => "output_serialization",
        _ => "other",
    }
}

fn truncate(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}
