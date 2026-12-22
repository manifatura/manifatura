use std::sync::Arc;

use manifatura_actions::{Actions, Authorization, Authorize, MemoryJournal};
use manifatura_core::{
    Agent, ErrorKind, MemoryStore, Response, Runtime, SessionId, Tool, ToolCx, hook,
};
use manifatura_otel::OtelHooks;
use manifatura_testing::ScriptedProvider;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry::trace::{Status, TracerProvider as _};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use serde_json::json;

fn attr(span: &SpanData, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.as_str().into_owned())
}

fn has_attr(span: &SpanData, key: &str) -> bool {
    span.attributes.iter().any(|kv| kv.key.as_str() == key)
}

#[tokio::test]
async fn emits_genai_span_hierarchy_without_leaking_content_by_default() {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let otel = OtelHooks::new(provider.tracer("test"));

    let echo = Tool::new("echo", "echoes input")
        .run_json(json!({"type": "object"}), |input, _| async move {
            Ok(format!("echoed:{input}"))
        });
    let p = ScriptedProvider::new()
        .call("echo", json!({"secret": "top-secret"}))
        .text("all done");
    let rt = Runtime::builder()
        .provider(p)
        .store(Arc::new(MemoryStore::new()))
        .hooks(otel.hooks())
        .model("m-test")
        .build();
    let agent = Agent::new("secret system instructions").tool(echo);
    let s = rt.session(&agent, SessionId::from("conv-1"));
    let reply = s
        .prompt("my private prompt")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "all done");

    let spans = exporter.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 4, "expected 1 turn + 2 chat + 1 tool spans");

    let turn = spans
        .iter()
        .find(|s| s.name == "invoke_agent")
        .expect("invoke_agent span");
    assert_eq!(
        attr(turn, "gen_ai.operation.name").as_deref(),
        Some("invoke_agent")
    );
    assert_eq!(
        attr(turn, "gen_ai.conversation.id").as_deref(),
        Some("conv-1")
    );
    assert_eq!(
        attr(turn, "manifatura.turn.status").as_deref(),
        Some("completed")
    );

    let chats: Vec<_> = spans.iter().filter(|s| s.name == "chat m-test").collect();
    assert_eq!(chats.len(), 2);
    for c in &chats {
        assert_eq!(c.span_context.trace_id(), turn.span_context.trace_id());
        assert_eq!(c.parent_span_id, turn.span_context.span_id());
        assert_eq!(attr(c, "gen_ai.request.model").as_deref(), Some("m-test"));
        assert!(!has_attr(c, "gen_ai.system_instructions"));
        assert!(!has_attr(c, "gen_ai.input.messages"));
        assert!(!has_attr(c, "gen_ai.output.messages"));
    }

    let tool = spans
        .iter()
        .find(|s| s.name == "execute_tool echo")
        .expect("execute_tool span");
    assert_eq!(tool.span_context.trace_id(), turn.span_context.trace_id());
    assert_eq!(tool.parent_span_id, turn.span_context.span_id());
    assert_eq!(attr(tool, "gen_ai.tool.name").as_deref(), Some("echo"));
    assert!(!has_attr(tool, "gen_ai.tool.call.arguments"));
    assert!(!has_attr(tool, "gen_ai.tool.call.result"));
}

#[tokio::test]
async fn record_content_captures_and_truncates_payloads() {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let otel = OtelHooks::new(provider.tracer("test"))
        .record_content(true)
        .max_content_bytes(12);

    let echo = Tool::new("echo", "echoes").run_json(json!({"type": "object"}), |_, _| async {
        Ok("a very long tool result string")
    });
    let p = ScriptedProvider::new()
        .call("echo", json!({"k": "0123456789abcdef"}))
        .text("final reply");
    let rt = Runtime::builder()
        .provider(p)
        .runner(Actions::new(MemoryJournal::new()))
        .store(Arc::new(MemoryStore::new()))
        .hooks(otel.hooks())
        .model("m")
        .build();
    let agent = Agent::new("long system prompt text").tool(echo);
    let s = rt.session(&agent, SessionId::from("conv-content"));
    s.prompt("hello").await.unwrap().wait().await.unwrap();

    let spans = exporter.get_finished_spans().unwrap();
    let chat = spans.iter().find(|s| s.name == "chat m").unwrap();
    let sys = attr(chat, "gen_ai.system_instructions").unwrap();
    assert!(
        sys.ends_with('…'),
        "expected truncated system prompt, got {sys}"
    );
    assert!(has_attr(chat, "gen_ai.input.messages"));
    assert!(has_attr(chat, "gen_ai.output.messages"));

    let tool = spans
        .iter()
        .find(|s| s.name == "execute_tool echo")
        .unwrap();
    assert!(
        attr(tool, "gen_ai.tool.call.arguments")
            .unwrap()
            .ends_with('…')
    );
    assert!(
        attr(tool, "gen_ai.tool.call.result")
            .unwrap()
            .ends_with('…')
    );
}

#[tokio::test]
async fn child_session_spans_link_under_parent_tool_span_via_lineage() {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let otel = OtelHooks::new(provider.tracer("test"));

    let worker = Agent::new("sub").name("worker");
    let delegate = Tool::new("delegate", "runs child").run_json(
        json!({"type": "object"}),
        move |_, cx: ToolCx| {
            let worker = worker.clone();
            async move {
                let child_id = SessionId::from(format!("{}.worker", cx.session_id()));
                let child = cx.child(&worker, child_id);
                let reply = child
                    .prompt("sub-task")
                    .await
                    .unwrap()
                    .wait()
                    .await
                    .unwrap()
                    .into_reply()
                    .unwrap();
                Ok(reply.text)
            }
        },
    );

    let p = ScriptedProvider::new()
        .call("delegate", json!({}))
        .text("child answer")
        .text("parent answer");
    let rt = Runtime::builder()
        .provider(p)
        .runner(Actions::new(MemoryJournal::new()))
        .store(Arc::new(MemoryStore::new()))
        .hooks(otel.hooks())
        .model("m")
        .build();
    let parent = rt.session(
        &Agent::new("lead").tool(delegate),
        SessionId::from("root-1"),
    );
    let reply = parent
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "parent answer");

    let spans = exporter.get_finished_spans().unwrap();
    let parent_tool = spans
        .iter()
        .find(|s| s.name == "execute_tool delegate")
        .expect("parent tool span");
    let child_turn = spans
        .iter()
        .find(|s| {
            s.name == "invoke_agent"
                && attr(s, "gen_ai.conversation.id").as_deref() == Some("root-1.worker")
        })
        .expect("child invoke_agent span");

    assert_eq!(
        child_turn.span_context.trace_id(),
        parent_tool.span_context.trace_id()
    );
    assert_eq!(
        child_turn.parent_span_id,
        parent_tool.span_context.span_id()
    );
    assert_eq!(
        attr(child_turn, "manifatura.lineage.root").as_deref(),
        Some("root-1")
    );
    assert_eq!(
        attr(child_turn, "manifatura.lineage.parent").as_deref(),
        Some("root-1")
    );
    assert_eq!(
        attr(child_turn, "manifatura.lineage.depth").as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn records_errors_retries_suspensions_and_metrics_without_leaking_spans() {
    let span_exporter = InMemorySpanExporter::default();
    let tracer_provider = SdkTracerProvider::builder()
        .with_simple_exporter(span_exporter.clone())
        .build();
    let metric_exporter = InMemoryMetricExporter::default();
    let meter_provider = SdkMeterProvider::builder()
        .with_periodic_exporter(metric_exporter.clone())
        .build();
    let meter = meter_provider.meter("test");
    let otel = OtelHooks::new(tracer_provider.tracer("test")).with_meter(&meter);

    let tool = |name: &str| {
        Tool::new(name, "never runs")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("ran") })
    };

    // 1. Model error followed by retry + denied tool.
    let p = ScriptedProvider::new()
        .with(|_| Response::error(ErrorKind::RateLimited, "slow down"))
        .call("blocked", json!({}))
        .text("recovered");
    let rt = Runtime::builder()
        .provider(p)
        .runner(Actions::new(MemoryJournal::new()))
        .store(Arc::new(MemoryStore::new()))
        .hooks(otel.hooks())
        .model("m")
        .build();
    let agent = Agent::new("x")
        .tool(tool("blocked"))
        .on(|e: hook::ModelError, _| async move {
            if e.attempt == 1 {
                hook::Recover::Retry
            } else {
                hook::Recover::Fail
            }
        })
        .on(|e: Authorize, _| async move {
            if e.action.name == "blocked" {
                Authorization::Deny("no".into())
            } else {
                Authorization::Allow
            }
        });
    let s = rt.session(&agent, SessionId::from("conv-err"));
    let reply = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "recovered");

    // 2. Suspended tool closes its open execute_tool span cleanly on TurnCompleted.
    let p2 = ScriptedProvider::new().call("wait_tool", json!({}));
    let rt2 = Runtime::builder()
        .provider(p2)
        .runner(Actions::new(MemoryJournal::new()))
        .store(Arc::new(MemoryStore::new()))
        .hooks(otel.hooks())
        .model("m")
        .build();
    let agent2 = Agent::new("x")
        .tool(tool("wait_tool"))
        .on(|_: Authorize, _| async {
            Authorization::Suspend {
                kind: "approval".into(),
                data: json!({}),
            }
        });
    let s2 = rt2.session(&agent2, SessionId::from("conv-susp"));
    let susp = s2
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_suspended()
        .unwrap();
    assert_eq!(susp.kind, "approval");

    let spans = span_exporter.get_finished_spans().unwrap();
    // Failed model attempt span has Error status.
    assert!(spans.iter().any(|s| s.name == "chat m"
        && matches!(s.status, Status::Error { .. })
        && attr(s, "error.type").as_deref() == Some("RateLimited")));
    // Denied tool span has Error status + error.type=denied.
    assert!(spans.iter().any(|s| s.name == "execute_tool blocked"
        && matches!(s.status, Status::Error { .. })
        && attr(s, "error.type").as_deref() == Some("denied")));
    // Suspended tool + turn both closed cleanly.
    assert!(spans.iter().any(|s| s.name == "execute_tool wait_tool"
        && attr(s, "manifatura.tool.decision").as_deref() == Some("suspended")));
    assert!(spans.iter().any(|s| s.name == "invoke_agent"
        && attr(s, "manifatura.turn.status").as_deref() == Some("suspended")));

    // Flush and verify GenAI metrics were recorded.
    meter_provider.force_flush().unwrap();
    let finished_metrics = metric_exporter.get_finished_metrics().unwrap();
    let metric_names: Vec<String> = finished_metrics
        .iter()
        .flat_map(|rm| rm.scope_metrics())
        .flat_map(|sm| sm.metrics())
        .map(|m| m.name().to_string())
        .collect();
    assert!(
        metric_names
            .iter()
            .any(|n| n == "gen_ai.client.token.usage")
    );
    assert!(
        metric_names
            .iter()
            .any(|n| n == "gen_ai.client.operation.duration")
    );
    assert!(metric_names.iter().any(|n| n == "manifatura.tool.duration"));
    assert!(metric_names.iter().any(|n| n == "manifatura.errors"));
}

fn exporter() -> (InMemorySpanExporter, SdkTracerProvider) {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    (exporter, provider)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_joins_the_trace_of_the_request_it_answers() {
    use opentelemetry::Context;
    use opentelemetry::trace::{TraceContextExt, Tracer};

    let (exporter, provider) = exporter();
    let tracer = provider.tracer("test");
    let otel = OtelHooks::new(tracer.clone());
    let rt = Runtime::builder()
        .provider(
            ScriptedProvider::new()
                .text("one")
                .text("two")
                .text("three"),
        )
        .hooks(otel.hooks())
        .model("m")
        .build();
    let s = rt.session(&Agent::new("x"), SessionId::from("conv"));
    let request = || Context::new().with_span(tracer.start("POST /chat"));
    let (first, second) = (request(), request());
    for cx in [&first, &second] {
        let _parent = otel.parent(s.id(), cx.clone());
        s.prompt("q").await.unwrap().wait().await.unwrap();
    }
    // The guards are gone: this turn has a trace of its own.
    s.prompt("q").await.unwrap().wait().await.unwrap();

    let turns: Vec<_> = exporter
        .get_finished_spans()
        .unwrap()
        .into_iter()
        .filter(|s| s.name == "invoke_agent")
        .collect();
    for (turn, cx) in turns.iter().zip([&first, &second]) {
        let parent = cx.span().span_context().clone();
        assert_eq!(turn.span_context.trace_id(), parent.trace_id());
        assert_eq!(turn.parent_span_id, parent.span_id());
    }
    assert_eq!(
        turns[2].parent_span_id,
        opentelemetry::trace::SpanId::INVALID
    );
}

#[tokio::test]
async fn an_older_guard_leaves_a_newer_parent_set() {
    use opentelemetry::Context;
    use opentelemetry::trace::{TraceContextExt, Tracer};

    let (exporter, provider) = exporter();
    let tracer = provider.tracer("test");
    let otel = OtelHooks::new(tracer.clone());
    let rt = Runtime::builder()
        .provider(ScriptedProvider::new().text("one"))
        .hooks(otel.hooks())
        .model("m")
        .build();
    let s = rt.session(&Agent::new("x"), SessionId::from("conv"));
    let newer = Context::new().with_span(tracer.start("newer"));
    let old = otel.parent(s.id(), Context::new().with_span(tracer.start("older")));
    let _new = otel.parent(s.id(), newer.clone());
    drop(old);
    s.prompt("q").await.unwrap().wait().await.unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    let turn = spans.iter().find(|s| s.name == "invoke_agent").unwrap();
    assert_eq!(turn.parent_span_id, newer.span().span_context().span_id());
}

#[tokio::test]
async fn input_tokens_count_cached_ones() {
    use manifatura_core::{Content, StopReason, Usage};

    let (exporter, provider) = exporter();
    let mut response = manifatura_testing::reply(vec![Content::text("hi")], StopReason::Stop);
    response.usage = Usage {
        input: 10,
        cache_read: 80,
        cache_write: 5,
        output: 3,
        ..Usage::default()
    };
    let rt = Runtime::builder()
        .provider(ScriptedProvider::new().respond(response))
        .hooks(OtelHooks::new(provider.tracer("test")).hooks())
        .model("m")
        .build();
    let s = rt.session(&Agent::new("x"), SessionId::from("conv"));
    s.prompt("q").await.unwrap().wait().await.unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 2);
    for span in &spans {
        let get = |key| attr(span, key);
        assert_eq!(get("gen_ai.usage.input_tokens").as_deref(), Some("95"));
        assert_eq!(
            get("gen_ai.usage.cache_read.input_tokens").as_deref(),
            Some("80")
        );
        assert_eq!(
            get("gen_ai.usage.cache_write.input_tokens").as_deref(),
            Some("5")
        );
    }
}

#[tokio::test]
async fn an_aborted_turn_is_no_error() {
    let (exporter, provider) = exporter();
    let rt = Runtime::builder()
        .provider(ScriptedProvider::new().hangs())
        .hooks(OtelHooks::new(provider.tracer("test")).hooks())
        .model("m")
        .build();
    let s = rt.session(&Agent::new("x"), SessionId::from("conv"));
    let turn = s.prompt("q").await.unwrap();
    let abort = turn.abort_handle();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        abort.abort();
    });
    turn.wait().await.unwrap_err();
    let spans = exporter.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 2);
    assert!(spans.iter().all(|s| s.status == Status::Unset), "{spans:?}");
    let turn = spans.iter().find(|s| s.name == "invoke_agent").unwrap();
    assert_eq!(
        attr(turn, "manifatura.turn.status").as_deref(),
        Some("aborted")
    );
}

#[tokio::test]
async fn a_workflows_model_calls_are_traced_under_its_parent() {
    use manifatura_core::{Message, ModelRequest};
    use manifatura_flow::{FlowRunner, Graph, Next};
    use opentelemetry::Context;
    use opentelemetry::trace::{TraceContextExt, Tracer};

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct Route {
        ok: bool,
    }
    let (exporter, provider) = exporter();
    let tracer = provider.tracer("test");
    let otel = OtelHooks::new(tracer.clone());
    let flow = Graph::<bool>::new("route")
        .model_node::<Route, _, _>(
            "route",
            |_| ModelRequest::new("small", vec![Message::user("route")]),
            |s, r| {
                *s = r.ok;
                Ok(Next::End)
            },
        )
        .build()
        .unwrap();
    let rt = Runtime::builder()
        .provider(ScriptedProvider::new().text(r#"{"ok":true}"#))
        .hooks(otel.hooks())
        .build();
    let coord = rt.session(&Agent::new("flow"), SessionId::from("wf"));
    let cx = Context::new().with_span(tracer.start("job"));
    let _parent = otel.parent(coord.id(), cx.clone());
    FlowRunner::new(flow).run(&coord, false).await.unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    let call = spans.iter().find(|s| s.name == "chat small").unwrap();
    assert_eq!(
        call.span_context.trace_id(),
        cx.span().span_context().trace_id()
    );
}
