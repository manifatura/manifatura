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

## Span hierarchy

| Span | Kind | Parent | Key attributes |
| --- | --- | --- | --- |
| `invoke_agent` | `Internal` | Current OTel context, or parent `execute_tool` / `invoke_agent` via `Lineage` | `gen_ai.operation.name`, `gen_ai.conversation.id`, `manifatura.turn.id`, `manifatura.turn.status`, `gen_ai.usage.{input,output}_tokens`, `manifatura.lineage.{root,parent,depth}` |
| `chat <model>` | `Client` | Turn's `invoke_agent` | `gen_ai.operation.name`, `gen_ai.request.model`, `gen_ai.usage.{input,output}_tokens`, `gen_ai.response.finish_reasons`, `manifatura.step`, `error.type` |
| `execute_tool <name>` | `Internal` | Turn's `invoke_agent` | `gen_ai.operation.name`, `gen_ai.tool.name`, `gen_ai.tool.call.id`, `manifatura.tool.is_error`, `error.type` |

## Privacy

`record_content` defaults to `false`: prompts, system instructions, model outputs, tool arguments, and tool results are omitted from spans unless you opt in with `.record_content(true)` (capped by `.max_content_bytes(...)`, default 16 KiB).
