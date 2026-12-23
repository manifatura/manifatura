# Observability (`manifatura-otel`)

`manifatura-otel` instruments `manifatura` with OpenTelemetry GenAI spans and optional metrics using only public hooks and events (zero core changes, no exporter vendor lock-in).

Enable it with the `otel` feature on `manifatura`, or depend on `manifatura-otel` directly.

## Setup

Attach `OtelHooks::hooks()` at the `Runtime` level so every session and nested child session shares one trace hierarchy:

```rust
use manifatura::{Agent, Runtime, SessionId};
use manifatura::otel::OtelHooks;
use opentelemetry::trace::TracerProvider as _;

let tracer = tracer_provider.tracer("my-app");
let meter = meter_provider.meter("my-app");

let otel = OtelHooks::new(tracer)
    .with_meter(&meter)
    .record_content(false); // default: never record prompts or tool I/O

let rt = Runtime::builder()
    .provider(provider)
    .hooks(otel.hooks())
    .model("gpt-5")
    .build();
```

## Joining a request's trace

A session runs its turns on a task of its own, where the caller's current OpenTelemetry context is not set. Name the parent, and the turn and the sessions it starts join that trace:

```rust
let _parent = otel.parent(session.id(), opentelemetry::Context::current());
session.prompt(text).await?.wait().await?;
```

The parent is unset when the guard is dropped. Without one, each turn starts a trace.

## Span hierarchy

| Span | Kind | Parent | Key attributes |
| --- | --- | --- | --- |
| `invoke_agent` | `Internal` | The context given to `OtelHooks::parent`, or parent `execute_tool` / `invoke_agent` via `Lineage` | `gen_ai.operation.name`, `gen_ai.conversation.id`, `manifatura.turn.id`, `manifatura.turn.status`, `gen_ai.usage.{input,output}_tokens`, `manifatura.lineage.{root,parent,depth}` |
| `chat <model>` | `Client` | Turn's `invoke_agent` | `gen_ai.operation.name`, `gen_ai.request.model`, `gen_ai.usage.{input,output}_tokens`, `gen_ai.response.finish_reasons`, `manifatura.step`, `error.type` |
| `execute_tool <name>` | `Internal` | Turn's `invoke_agent` | `gen_ai.operation.name`, `gen_ai.tool.name`, `gen_ai.tool.call.id`, `manifatura.tool.is_error`, `error.type` |

`gen_ai.usage.input_tokens` counts all input, cached or not, as the conventions ask; `gen_ai.usage.cache_read.input_tokens` and `gen_ai.usage.cache_write.input_tokens` say how much of it a prompt cache held. A turn someone aborted has the status `aborted` and is not an error.

## Privacy

`record_content` defaults to `false`: prompts, system instructions, model outputs, tool arguments, and tool results are omitted from spans unless you opt in with `.record_content(true)` (capped by `.max_content_bytes(...)`, default 16 KiB).
