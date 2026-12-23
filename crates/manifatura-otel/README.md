# manifatura-otel

[![crates.io](https://img.shields.io/crates/v/manifatura-otel.svg)](https://crates.io/crates/manifatura-otel)
[![docs.rs](https://img.shields.io/docsrs/manifatura-otel)](https://docs.rs/manifatura-otel)

OpenTelemetry GenAI tracing and metrics for [manifatura](https://crates.io/crates/manifatura), built purely as a `manifatura_core::Hooks` bundle (zero changes to `manifatura-core`, zero exporter vendor lock-in).

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate as `manifatura::otel` (`otel` feature, off by default).

- **GenAI semantic spans:** `invoke_agent` (per turn), `chat <model>` (per model call), and `execute_tool <tool>` (per tool call), with token usage, finish reasons, error statuses, and suspension metadata.
- **Automatic parent→child lineage linking:** Nested child sessions (spawned from tools, hooks, or `manifatura-flow`) automatically link under the parent tool or turn span via `HookCx::lineage()`.
- **Privacy-safe by default:** Prompts, model outputs, and tool arguments/results are omitted unless `.record_content(true)` is explicitly enabled (with a configurable byte cap).
- **Optional GenAI metrics:** Pass any `opentelemetry::metrics::Meter` via `.with_meter(meter)` to record token usage histograms, model/tool durations, and error counters.

- [API reference](https://docs.rs/manifatura-otel)
- Guide: [Observability](https://github.com/onatm/manifatura/blob/main/docs/otel.md)
- [manifatura's README](https://github.com/onatm/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
