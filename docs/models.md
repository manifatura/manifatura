# Models

The loop talks to models through one trait, `Provider`. `manifatura::providers` has a provider for OpenAI-compatible servers, one for OpenAI's Responses API, one for Anthropic's Messages API, and a registry that routes `provider/model-id` names to them; anything else is a `Provider` of your own.

## The registry

`providers::from_env()` registers [llama.cpp](https://github.com/ggml-org/llama.cpp)'s `llama-server` as `llamacpp`, at `LLAMACPP_URL` (default `http://localhost:8080`), OpenAI as `openai` when `OPENAI_API_KEY` is set, [OpenRouter](https://openrouter.ai) as `openrouter` when `OPENROUTER_API_KEY` is set, and, with the `providers-anthropic` feature, Anthropic's API as `anthropic` when `ANTHROPIC_API_KEY` is set. The default model is `MANIFATURA_MODEL`.

A registry is shared: its clones see the same providers, and `Models::set` and `Models::remove` change them while sessions run, so an app can connect a provider without rebuilding its runtime.

A model is named `provider/model-id`, so `llamacpp/qwen3.5-9b` goes to llama.cpp as `qwen3.5-9b`, and `vllm/qwen3.5-32b` to a server registered as `vllm`. The provider ends at the first `/`, so a gateway's ids, which hold slashes of their own, pass through whole: `openrouter/anthropic/claude-opus-5-5` goes to `openrouter` as `anthropic/claude-opus-5-5`. The model comes from, in order: the session (`Session::set_model`), the agent (`Agent::model`), the runtime (`RuntimeBuilder::model`), then the provider's default.

Other OpenAI-compatible servers (vLLM, hosted APIs) register by name, in code or from an app's config file:

```rust
use manifatura::providers::{Models, OpenAi};

let models = Models::new()
    .with("vllm", OpenAi::compatible("http://gpu-box:8000/v1"))
    .with("groq", OpenAi::compatible("https://api.groq.com/openai/v1").key(groq_key))
    .with("openrouter", OpenAi::openrouter(openrouter_key).header("X-OpenRouter-Title", "My app"))
    .with_default("vllm/qwen3.5-32b");
```

```rust
use manifatura::providers::{self, ProviderConfig};

let config: ProviderConfig = toml::from_str(
    r#"
    api = "openai"
    base_url = "http://gpu-box:8000/v1"
    api_key_env = "VLLM_KEY"
    context_window = 32768

    [models."qwen3.5-32b"]
    reasoning = { efforts = ["low", "medium", "high"] }
    "#,
)?;
let models = providers::from_env()?;
models.configure("vllm", &config)?;
```

`api` is `openai` (Chat Completions), `openrouter`, or `anthropic` (with the `providers-anthropic` feature; it needs a key). A config sets `headers`, and `compat` for how a server differs from OpenAI's API (below). `models` says what is known of each model over what the server says, as `Models::set_override` does in code: `name`, `context_window`, `max_output`, `reasoning` (`"none"`, `"unknown"` or `{ efforts = [...] }`) and `images`.

The context window is what the loop reports in events and what `kit::compaction::auto` measures against. A provider's model list gives it where the server says (below). Nothing is assumed: a limit nobody gave is `None` in `ModelInfo`, and an override (`context_window`, `max_output`, or `Models::set_override`) gives it for a server that doesn't say. An override names a model the provider knows nothing of, too.

### OpenAI-compatible servers and `Compat`

Servers that speak Chat Completions differ in small ways. `compat::Compat` writes them down, so a server is configured, not coded:

| Field | Values |
|---|---|
| `max_tokens` | `max_tokens` (default), or `max_completion_tokens`, which OpenAI's reasoning models require |
| `effort` | `reasoning_effort` (default: `"reasoning_effort": "high"`), `object` (`"reasoning": {"effort": "high"}`), or `omit` |
| `replay` | `none` (default), or `details`: the `reasoning_details` the server streamed go back unchanged on their assistant message, which OpenRouter needs to keep a model's reasoning across tool calls; or `as_received`: those if the server streamed any, otherwise the reasoning text in the field it came in, `reasoning_content` or `reasoning` |
| `cache` | `none` (default), `all`, or `{ for_models = ["anthropic/"] }`: `cache_control` markers on the system prompt and the latest message, for models that cache only with them |
| `cache_ttl` | `"5m"` or `"1h"`: how long marked prompts stay cached; unset, the server's default |

`OpenAi::new(key)` uses `Compat::openai()`, and `OpenAi::openrouter(key)` uses `Compat::openrouter()`: effort as an object, reasoning details sent back, and cache markers for `anthropic/` models.

`OpenAi::compatible(url)` uses `Compat::default()`, which sends no reasoning back: after a tool call, a reasoning model sees what it did but not why. For a server that streams reasoning and takes it back, set `replay` to `as_received`.

`Provider::models` on an `OpenAi` reads the server's `/models`. It takes what the listing says of each model: OpenRouter's name, context length, output limit, input modalities and reasoning levels (`none` is a level only where reasoning is not mandatory), vLLM's `max_model_len`, and llama.cpp's context size and whether its model reads images from its `/props`. A model named by its `.gguf` file is named by the file. What the server does not say stays unknown: no window, output limit or `images` (`None`), and reasoning levels `Unknown`. A model of which nobody said whether it reads images is sent them; where it can't take them, say so with `ModelOverride::images(false)`. The listing is kept, and `model_info` answers from it.

## What a model is and can do

A provider describes each model it serves with a `ModelInfo`: its id, a name for people, its context window and output limit, whether it reads images, and the reasoning levels it takes. `Provider::model_info(model)` says what the provider knows without asking anyone, and `Provider::models()` lists what it serves, asking the API where it can. Through `Models`, both give ids as `provider/model-id`, and `Models::models()` lists every registered provider's models in turn.

`ModelInfo::reasoning` is a `Reasoning`:

| `Reasoning` | Meaning |
|---|---|
| `Efforts(levels)` | These levels, from the least. `Effort::Off` is among them only when the model can stop reasoning. |
| `Unknown` | Not known, as for a model on a local server. Any level is sent as asked, and the server may refuse it. |
| `None` | The model has no reasoning control. |

The default effort is no effort: a request whose `reasoning` is `None` sends nothing, and the model reasons as it does by default. A level the model does not take fails before it is sent, with `ErrorKind::InvalidRequest` naming the levels it does take (`ModelInfo::check`), whether the request comes from the loop or straight to `Models`. Nothing is quietly swapped for another level. An app that wants the nearest level asks for `Reasoning::fit(wanted)`, and `Reasoning::least()` is the least a model takes, which is what `kit::compaction`'s summarizer uses.

A `ModelRef` names a model with an effort, `provider/model-id#effort`, for a config file or a command line: `anthropic/claude-opus-5-5#high`. `#default`, or no `#`, is the model's default. `ModelRef::spec()` is the `provider/model-id` part, for `Agent::model`, and `effort` goes to `Agent::reasoning`.

```rust
use manifatura::{ModelRef, Reasoning};

let pick: ModelRef = "openrouter/anthropic/claude-opus-5-5#high".parse()?;
let info = models.model_info(&pick.spec());
let effort = match (pick.effort, &info) {
    (Some(e), Some(info)) => info.reasoning.fit(e), // lenient: the nearest level it takes
    (e, _) => e,
};
let agent = agent.model(pick.spec());
let agent = match effort {
    Some(e) => agent.reasoning(e),
    None => agent,
};
```

## OpenAI's Responses API and Sign in with ChatGPT

With the `providers-responses` feature, `providers::responses::Responses` speaks OpenAI's Responses API. It is stateless (`store: false`, the whole conversation in every request) and sends reasoning back as the encrypted items the API returned. Each message the model writes keeps its `phase`, an update while it works or its final answer (`Content::Text::phase`), which the models that give one need back on later requests. Its bearer token comes from a key or from `Credentials`, a trait for tokens that refresh:

```rust
use manifatura::providers::responses::Responses;

let provider = Responses::new("https://api.openai.com/v1").key(openai_key);
```

The request asks for what the app set, and nothing else. `Responses::reasoning_summary(ReasoningSummary::Auto)` (or `Concise`, `Detailed`) asks the model to summarise its reasoning, streamed as `ReasoningDelta`; unset, it writes none. Whether the model may call several tools at once is the API's default.

OpenAI caches prompts by itself. The system prompt goes as a `developer` message at the start of the input, not as `instructions`, which GPT-6.2 and later never cache. GPT-5.6 and later do so up to the last user message or tool result, and a system note goes to them as a user message. So a note that a `Context` hook adds to one request, and that isn't in the next, keeps the next one from reading the conversation from the cache. `Responses::cache_breakpoints(CacheMarkers::ForModels(vec!["gpt-5.6".into(), "gpt-6".into()]))` marks the end of the conversation before such notes. It names the models because earlier ones refuse the mark. A recorded note needs no mark, and is usually the better choice: see [system prompts](system-prompts.md#keeping-the-prompt-cache-warm).

The `auth` feature (the `manifatura-auth` crate) adds sign-ins that supply those credentials. `auth::openai::SignIn` is OpenAI's Sign in with ChatGPT, so an agent's requests run on the user's ChatGPT plan rather than an API key. The app registers itself on the first sign-in, the browser returns to a callback on `127.0.0.1`, and the tokens are kept in one owner-only file per app:

```rust
use manifatura::auth::openai::{SignIn, USAGE_URL};

let sign_in = SignIn::new("my-app", SignIn::default_path("my-app"));
if sign_in.account().is_none() {
    let login = sign_in.login().await?;
    println!("Open {}", login.url());
    login.finish().await?;
}
let model = sign_in.models().await?[0].slug.clone(); // the models the plan offers
let rt = Runtime::builder().provider(sign_in.provider()).model(model).build();
println!("Using ChatGPT plan · Manage usage: {USAGE_URL}"); // as OpenAI's guidelines ask
```

`examples/sign-in.rs` signs in, lists the models and asks one.

## Anthropic's Messages API

With the `providers-anthropic` feature, `providers::anthropic::Anthropic` speaks Anthropic's Messages API. It sends the key as `x-api-key`, and the whole conversation in every request:

```rust
use manifatura::providers::{Anthropic, Models};

let models = Models::new()
    .with("anthropic", Anthropic::new(anthropic_key))
    .with_default("anthropic/claude-opus-5-5");
```

Prompt caching is off until the app turns it on, and without it Anthropic's API caches nothing: an app that sends the same prompt again, as every multi-turn session does, wants `Anthropic::cache(true)` (`cache = true` in a config). Each request then marks three cache breakpoints: the last tool, the system prompt and the last block of the conversation, before any system notes it ends with. The next request reads everything up to its previous last message from the cache, so a long session pays full price only for what is new. `Anthropic::cache_ttl(CacheTtl::OneHour)` keeps them an hour rather than the API's five minutes, at a higher price to write. `Usage::cache_read` and `Usage::cache_write` say how many input tokens the cache served and stored.

The request's `reasoning` sets the thinking. With none, the request asks for nothing and the model thinks at its default. An effort turns on adaptive thinking at that effort, with a summary of the reasoning streamed as `ReasoningDelta`. `anthropic::model_info` says which efforts each current model takes: Claude Opus 5.5 and the Fable and Mythos models cannot turn thinking off, so the registry refuses `Effort::Off` for them before sending; Claude Sonnet 5.5 takes it as thinking `between_tools`. Thinking blocks keep their signature, or a redacted block its data, and go back unchanged on later requests to the same model.

An effort changed mid-session goes as a per-message effort, a `role: "system"` message with `output_config.effort`, on the models that take one (Claude Fable 5.1 and 5.2, Mythos 5.1 and 5.2, Opus 5 and 5.5, Sonnet 5.5 and Haiku 5.5), with the beta header it needs. The request keeps asking for the effort the conversation started at, so the prompt cache holds and the thinking already sent stays valid. A change to or from no effort, or `Off`, and a model without per-message effort, ask for the effort in force instead, which starts the cache again.

`Provider::models` lists the API's `/v1/models`, with the efforts `model_info` knows of each. The API requires an output limit: a request with none asks for the most the model can write (its `max_output`), and when that is unknown too, the call fails before it is sent, with `ErrorKind::InvalidRequest`. `Anthropic::header` adds a header to every request, such as `anthropic-beta`, and `Anthropic::base_url` points it at a proxy. When the model declines to answer (`refusal`), or its output never matches the schema asked for (`schema_enforcement_failed`), the call ends with `StopReason::Error`, kind `Other`.

## Google Gemini (AI Studio)

Enable `providers-gemini` and set `GEMINI_API_KEY` for `providers::from_env()` to register the Gemini Developer API as `google`. Select a model such as `google/gemini-2.5-flash`. To register it explicitly:

```rust
use manifatura::providers::{Gemini, Models};
let gemini = Gemini::key(std::env::var("GEMINI_API_KEY").unwrap());
let models = Models::new().with("google", gemini);
```

This provider streams from `generativelanguage.googleapis.com`. It does not use Vertex credentials.

## Google Vertex AI

Enable `providers-vertex` for Gemini with a Vertex express mode key. Register it explicitly:

```rust
use manifatura::providers::{Models, Vertex};
let vertex = Vertex::key(std::env::var("GOOGLE_CLOUD_API_KEY").unwrap());
let models = Models::new().with("google-vertex", vertex);
```

For a project, enable `auth-google` and use `Vertex::project("my-project", "global", manifatura::auth::google::ApplicationDefault::default())` instead. It returns a `Result` and accepts a region in place of `global`. The Google SDK discovers and refreshes credentials on demand. The model list is local: check availability in your project and location. Gemini signatures travel with the session as opaque native state.

## Errors

A failed model call reaches a `ModelError` hook, then, if no hook retries it, fails the turn with `Error::Model`. Its `kind` says what happened: `ContextOverflow`, `Auth`, `RateLimited`, `Server`, `Network`, `InvalidRequest`, `OutputLimit` or `Other`. `OutputLimit` is a reply that reached the output token limit in the middle of a tool call: the call is incomplete, so nothing of the reply runs or is recorded, and a hook may raise `max_tokens` in a `Request` hook and retry. A reply cut off in its text finishes the turn as it is. The providers send each request once and retry nothing: whether to try again is the app's, in a hook. They wait as long as it takes, too, unless the app sets a limit: `connect_timeout` and `read_timeout` on a provider (`connect_timeout_ms` and `read_timeout_ms` in its config), where a read timeout ends a stream that stalls but not one that keeps arriving. Without them, a stalled call waits until the turn is aborted. A retry is a model call like any other: it goes through the `Step` hooks again, so `kit::max_steps` counts it, and a hook that always retries ends at that limit. When the provider asked for a wait (`retry-after`), the error carries it as `retry_after`:

```rust
let agent = Agent::new("…").on(|e: hook::ModelError, _cx| async move {
    let transient = matches!(e.error.kind, ErrorKind::RateLimited | ErrorKind::Server | ErrorKind::Network);
    if transient && e.attempt < 3 {
        let wait = e.error.retry_after.unwrap_or(std::time::Duration::from_secs(2u64.pow(e.attempt as u32)));
        tokio::time::sleep(wait).await;
        return hook::Recover::Retry;
    }
    hook::Recover::Fail
});
```

`kit::retry()` is this hook, ready made: it retries `RateLimited`, `Server` and `Network` failures three times, whether the request failed or the stream broke after the reply had started. It waits about 2, 4, then 8 seconds, jittered so clients that failed together don't retry together, or the wait the provider asked for, giving up when that is longer than its longest wait. An abort during the wait ends the turn. `kit::Retry` sets the attempts and the backoff:

```rust
let agent = Agent::new("…").hooks(kit::Retry::default().attempts(5).hooks());
```

## Writing a provider

A provider streams a reply to a `ModelRequest`: the model name, the system prompt, the messages, the tools offered, an output limit, a reasoning effort, and whether the model may call the tools (`tool_choice`: `ToolChoice::Auto` by default, `ToolChoice::Off` for text only with the tools still declared). A provider that cannot keep a model from calling tools may ignore it. To make a request yourself, use `ModelRequest::new(model, messages)` and the setters for what the call uses: `system`, `tools`, `max_tokens`, `reasoning`, `tool_choice`. The stream yields text and reasoning as it comes, and ends with exactly one `StreamEvent::Done` carrying the whole reply. Failures are reported in `Done`, as `StopReason::Error`, never as a broken stream.

```rust
use manifatura::{
    Abort, BoxStream, Message, ModelInfo, ModelRequest, Provider, Reasoning, Response,
    StopReason, StreamEvent, Usage,
};

/// Repeats the last message back.
struct Echo;

impl Provider for Echo {
    fn stream(&self, req: ModelRequest, _abort: Abort) -> BoxStream<'static, StreamEvent> {
        let text = req.messages.last().map(Message::text).unwrap_or_default();
        let done = Response {
            message: Message::assistant(text.clone()),
            stop: StopReason::Stop,
            usage: Usage::default(),
        };
        Box::pin(futures::stream::iter([StreamEvent::TextDelta(text), StreamEvent::Done(done)]))
    }

    fn default_model(&self) -> Option<String> {
        Some("echo".into())
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        Some(ModelInfo::new(model).context_window(8_192).max_output(1_024).name("Echo").reasoning(Reasoning::None))
    }
}
```

- **Tool calls** are `Content::ToolCall { id, name, input }` blocks in the reply's message, with `StopReason::ToolUse`. A `StreamEvent::ToolCallStarted` lets a UI show the call before its input has streamed.
- **Structured outputs** go in `ModelRequest::output` (`OutputFormat::JsonObject` or `OutputFormat::JsonSchema { name, schema, strict }`). Each built-in provider translates it to its native wire parameter (OpenAI `response_format`, Responses `text.format`, Anthropic `output_config.format`, Gemini/Vertex `generationConfig.responseMimeType` + `responseJsonSchema`) and fails with `ErrorKind::InvalidRequest` when the format cannot be honored. Anthropic's API enforces every schema: the provider moves limits it refuses, such as `minimum`, into the description, and a map, a tuple or a value of any type is an `InvalidRequest` that names the field; a list of key and value pairs works in place of a map. For single-shot non-loop calls, `kit::generate_object<T>` derives the schema from `schemars::JsonSchema` and parses `T`.
- **Media** goes in `Content::Media { media_type, source }` with `MediaSource::Base64` or `MediaSource::Url` (constructors `Content::image`, `Content::image_url`, `Content::media`, `Content::media_url`). URL sources avoid writing multi-megabyte blobs into append-only session logs. Built-in providers map images, PDFs, and audio natively where supported and return `ErrorKind::InvalidRequest` for unsupported MIME types instead of silently dropping them.
- **What a tool returned besides text** is in the `media` of its `Content::ToolResult`: send it after the output, in the result where the API takes it there, or else after the batch's results with the number of the call it came from. Leave the output itself out of that label: it would go as the user's words. Images are already gone from a request to a model whose `ModelInfo` says it reads none.
- **Reasoning** goes in `Content::Thinking` blocks, and streams as `ReasoningDelta`. Spell `ModelRequest::reasoning` as the API wants it, and send nothing when it is `None`.
- **Provider state** that the API needs back on later requests (a thinking block's signature, encrypted reasoning) goes in the block's `native`, built with `Native::new(data)`. The runtime records which model wrote it and sends it back only to that model: in a request, a `Native` is always yours. Another model gets the block's readable text, and a block with neither is left out, so a session can move between models and providers.
- **A mid-session effort change** reaches the request as a `Content::EffortChange { from, to }`, in a `Role::System` message right after the message it followed, in the same place on every request. An API that can change effort mid-conversation without losing its prompt cache asks for the first `from` at the top of the request and sends each change where it sits. Any other provider skips these messages: `ModelRequest::reasoning` is the effort in force.
- **Models**: answer `model_info` from what the provider knows, and `models` from the API's list where it has one, filled in from that.
- **Usage** should count what the model processed: it is the context use apps see. When it reports nothing, context use comes only from the agent's estimator (`Agent::estimator`), if it has one.
- **Abort**: when `abort` fires, end the stream soon with `StopReason::Aborted`, keeping what was generated.
- **A full context** is `Response::error(ErrorKind::ContextOverflow, message)`, so `kit::compaction::on_overflow` can compact and retry.
- **Failures** are reported once, never retried inside the provider: retrying is the app's. A wait the API asked for goes in `ProviderError::retry_after`, and `Response::failed(error)` reports it.

A provider can run its model anywhere, including in the same process. [rustling](https://github.com/onatm/rustling) does that: its `chat` command's provider sends requests to an inference engine thread and maps the engine's events to `StreamEvent`s, with no HTTP in between.

Tests use `manifatura::testing::ScriptedProvider` (`testing` feature), which replies from a script and records every request. It fails on purpose too: `breaks_after(text, error)` streams some text and then breaks, `ends_after(text)` ends without a final response, and `hangs()` answers only when aborted. `testing::FailingStore` fails a store's writes, `testing::MemoryEnv` is an env whose files are in memory and which fails an operation on a path when told to (`fail(EnvOp::Read, path, kind)`), and `testing::tools` has tools that panic or ignore an abort.
