//! The deferred catalog (eve): tools flagged `deferred` stay out of the prompt (the core never
//! offers them). The model finds them with `find_tools` (BM25 over name, description and input
//! fields) and runs them with `run_tool`.
//!
//! `run_tool` exists only between the loop and the model: [`CatalogProvider`] turns a
//! `run_tool` call in the model's reply into a call of the real tool before the loop sees it,
//! and the real call back into `run_tool` when it sends the conversation. Every hook, the
//! runner, events and the session see the real tool, and the tools the model is offered never
//! change, so the provider's prompt cache holds.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::{self, BoxStream};
use manifatura_core::{
    Abort, Content, Hooks, ModelInfo, ModelRequest, Provider, ProviderError, Role, StreamEvent,
    Tool, ToolCall, ToolCx, ToolHandler, ToolOutcome, ToolResult, ToolSpec, hook,
};
use serde_json::{Value, json};

/// The name of the tool the model searches the catalog with.
pub const SEARCH_TOOL: &str = "find_tools";
/// The name of the tool the model runs a catalog tool through.
pub const CALL_TOOL: &str = "run_tool";

const RESULTS: usize = 5;

/// Offers `find_tools` and `run_tool` to each model call whose step has deferred tools, as the
/// `Step` hooks left them: a tool another hook leaves out, such as one a policy hides, is
/// neither listed nor found, wherever either is registered. Adding it twice does no harm. The runtime's provider must be a [`CatalogProvider`], which turns `run_tool` into a
/// call of the tool it names: a reply with a `run_tool` call it would have turned stops the
/// turn as `Error::Stopped` with kind `"no_catalog_provider"`.
pub fn catalog() -> Hooks {
    catalog_with(|_| None)
}

/// [`catalog`], with a line about each namespace of deferred tools (the part of their names
/// before `__`, such as an MCP server's name) in what `find_tools` says the catalog holds:
/// what it reaches, so the model can tell which tools own a resource before it searches.
/// `describe` is asked at each step, so descriptions can follow what is connected.
pub fn catalog_with(describe: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Hooks {
    let search = Tool::from_handler(
        search_spec(String::new()),
        Search {
            built: Arc::default(),
        },
    );
    let call = Tool::from_handler(call_spec(), Unwrapped);
    let describe = Arc::new(describe);
    Hooks::new()
        .on(move |e: hook::Step, _cx| {
            let (search, call) = (search.clone(), call.clone());
            async move {
                let mut e = e.without_tool(SEARCH_TOOL).without_tool(CALL_TOOL);
                e.tools.extend([search, call]);
                e
            }
        })
        // After every `Step` hook: what the catalog holds is the step's deferred tools as they
        // left them, wherever the catalog is registered.
        .on(move |mut e: hook::Request, cx| {
            let deferred: Vec<&Tool> = cx.tools().iter().filter(|t| t.is_deferred()).collect();
            if deferred.is_empty() {
                e.request
                    .tools
                    .retain(|t| t.name != SEARCH_TOOL && t.name != CALL_TOOL);
            } else if let Some(spec) = e.request.tools.iter_mut().find(|t| t.name == SEARCH_TOOL) {
                spec.description = search_spec(listing(&deferred, describe.as_ref())).description;
            }
            async move { e }
        })
        .on(|e: hook::Response, cx| {
            // A `CatalogProvider` leaves only calls it can't unwrap, which `run_tool` answers.
            let wrapped = e.message.content.iter().find_map(|c| match c {
                Content::ToolCall { id, name, input } if name == CALL_TOOL => {
                    let call = ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                    };
                    unwrap_call(&call).ok().map(|_| call.id)
                }
                _ => None,
            });
            if let Some(call) = wrapped {
                cx.stop("no_catalog_provider", json!({ "call": call }));
            }
            async move { e }
        })
}

/// The provider side of [`catalog`]: wraps the runtime's provider so `run_tool` exists only
/// between the loop and the model.
///
/// When a request offers `run_tool`:
///
/// - each call in the conversation of a tool the request doesn't offer, such as a deferred
///   one, is sent as the `run_tool` call it was;
/// - each `run_tool` call in the reply becomes a call of the tool it names, with the same id,
///   before the loop sees it ([`ToolCallStarted`](StreamEvent::ToolCallStarted) names that
///   tool, sent with the reply). A call it can't unwrap stays `run_tool`, whose result says why.
///
/// ```no_run
/// # fn demo(provider: impl manifatura_core::Provider + 'static) {
/// use manifatura_core::{Agent, Runtime};
/// use manifatura_kit as kit;
///
/// let rt = Runtime::builder()
///     .provider(kit::CatalogProvider::new(provider))
///     .hooks(kit::catalog())
///     .build();
/// # }
/// ```
#[derive(Clone)]
pub struct CatalogProvider(Arc<dyn Provider>);

impl std::fmt::Debug for CatalogProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogProvider").finish_non_exhaustive()
    }
}

impl CatalogProvider {
    /// Wraps `inner`.
    pub fn new(inner: impl Provider + 'static) -> Self {
        Self(Arc::new(inner))
    }
}

impl Provider for CatalogProvider {
    fn stream(&self, mut req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        if !req.tools.iter().any(|t| t.name == CALL_TOOL) {
            return self.0.stream(req, abort);
        }
        let offered: HashSet<String> = req.tools.iter().map(|t| t.name.clone()).collect();
        for message in req
            .messages
            .iter_mut()
            .filter(|m| m.role == Role::Assistant)
        {
            for content in &mut message.content {
                if let Content::ToolCall { name, input, .. } = content
                    && !offered.contains(name.as_str())
                {
                    *input = json!({ "name": name, "input": std::mem::take(input) });
                    *name = CALL_TOOL.to_string();
                }
            }
        }
        self.0
            .stream(req, abort)
            .flat_map(|event| {
                stream::iter(match event {
                    // Named once the call's input says which tool it runs.
                    StreamEvent::ToolCallStarted { name, .. } if name == CALL_TOOL => vec![],
                    StreamEvent::Done(mut response) => {
                        let mut events = Vec::new();
                        for content in &mut response.message.content {
                            let Content::ToolCall { id, name, input } = content else {
                                continue;
                            };
                            if name != CALL_TOOL {
                                continue;
                            }
                            let call = ToolCall {
                                id: id.clone(),
                                name: name.clone(),
                                input: input.clone(),
                            };
                            if let Ok(real) = unwrap_call(&call) {
                                *name = real.name;
                                *input = real.input;
                            }
                            events.push(StreamEvent::ToolCallStarted {
                                id: id.clone(),
                                name: name.clone(),
                            });
                        }
                        events.push(StreamEvent::Done(response));
                        events
                    }
                    other => vec![other],
                })
            })
            .boxed()
    }

    fn default_model(&self) -> Option<String> {
        self.0.default_model()
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        self.0.model_info(model)
    }

    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        self.0.models()
    }
}

/// What the catalog holds: each namespace of `deferred`, with its count and what `describe`
/// says of it.
fn listing(
    deferred: &[&Tool],
    describe: &(dyn Fn(&str) -> Option<String> + Send + Sync),
) -> String {
    let mut namespaces: BTreeMap<&str, usize> = BTreeMap::new();
    for t in deferred {
        *namespaces.entry(namespace(t.name())).or_default() += 1;
    }
    let described: Vec<(&str, usize, Option<String>)> = namespaces
        .into_iter()
        .map(|(ns, n)| (ns, n, describe(ns).filter(|d| !d.trim().is_empty())))
        .collect();
    let separator = if described.iter().any(|(_, _, d)| d.is_some()) {
        "; "
    } else {
        ", "
    };
    described
        .iter()
        .map(|(ns, n, d)| {
            let count = format!("{ns} ({n} tool{})", if *n == 1 { "" } else { "s" });
            match d {
                Some(description) => format!("{count}: {}", description.trim()),
                None => count,
            }
        })
        .collect::<Vec<_>>()
        .join(separator)
}

fn search_spec(listing: String) -> ToolSpec {
    ToolSpec::new(
        SEARCH_TOOL,
        format!(
            "Search the catalog of additional tools by keywords. Returns matching tool names, \
             descriptions and input schemas; run one with {CALL_TOOL}. Catalog: {listing}."
        ),
        json!({
            "type": "object",
            "properties": { "query": { "type": "string", "description": "Keywords." } },
            "required": ["query"]
        }),
    )
}

fn call_spec() -> ToolSpec {
    ToolSpec::new(
        CALL_TOOL,
        format!("Run a tool found with {SEARCH_TOOL}."),
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The tool's name." },
                "input": { "type": "object", "description": "The tool's input." }
            },
            "required": ["name", "input"]
        }),
    )
}

/// The call `run_tool` stands for, keeping the original call id.
fn unwrap_call(call: &ToolCall) -> Result<ToolCall, String> {
    let name = call.input["name"]
        .as_str()
        .ok_or_else(|| format!("{CALL_TOOL} needs a `name`"))?;
    if name == CALL_TOOL || name == SEARCH_TOOL {
        return Err(format!("{CALL_TOOL} cannot run `{name}`"));
    }
    let input = match &call.input["input"] {
        // Small models often put the arguments next to `name` instead of inside `input`.
        Value::Null => match &call.input {
            Value::Object(o) => Value::Object(
                o.iter()
                    .filter(|(k, _)| k.as_str() != "name")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
            _ => json!({}),
        },
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::String(s.clone())),
        v => v.clone(),
    };
    Ok(ToolCall {
        id: call.id.clone(),
        name: name.to_string(),
        input,
    })
}

/// The part before `__` (MCP style) or `.`; tools without one share `general`.
fn namespace(name: &str) -> &str {
    name.split_once("__")
        .or_else(|| name.split_once('.'))
        .map(|(ns, _)| ns)
        .unwrap_or("general")
}

struct Unwrapped;

#[async_trait]
impl ToolHandler for Unwrapped {
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        let call = ToolCall {
            id: cx.call_id().to_string(),
            name: CALL_TOOL.to_string(),
            input,
        };
        Ok(ToolResult::error(match unwrap_call(&call) {
            Err(msg) => msg,
            // The turn stops (`no_catalog_provider`) after this batch.
            Ok(_) => format!("{CALL_TOOL} needs kit's CatalogProvider"),
        }))
    }
}

/// `find_tools`: searches the deferred tools of the step the call came from.
struct Search {
    /// The index for the last set of deferred tools: steps usually defer the same tools, and
    /// it is worth building once.
    built: Arc<Mutex<Option<Built>>>,
}

/// The names of the deferred tools an index was built for, and the index.
type Built = (Vec<String>, Arc<Indexed>);

struct Indexed {
    specs: Vec<ToolSpec>,
    index: Index,
}

#[async_trait]
impl ToolHandler for Search {
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        let specs: Vec<ToolSpec> = cx
            .tools()
            .iter()
            .filter(|t| t.is_deferred())
            .map(|t| t.spec().clone())
            .collect();
        let names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
        let indexed = {
            let mut built = self.built.lock().unwrap();
            match built.as_ref() {
                Some((n, indexed)) if *n == names => indexed.clone(),
                _ => {
                    let indexed = Arc::new(Indexed {
                        index: Index::new(&specs),
                        specs,
                    });
                    *built = Some((names, indexed.clone()));
                    indexed
                }
            }
        };
        Ok(indexed.search(input))
    }
}

impl Indexed {
    fn search(&self, input: Value) -> ToolResult {
        let query = input["query"].as_str().unwrap_or_default();
        let hits = self.index.search(query, RESULTS);
        if hits.is_empty() {
            let names: Vec<&str> = self.specs.iter().map(|s| s.name.as_str()).collect();
            return ToolResult::ok(format!(
                "No tools matched `{query}`. All tools: {}",
                names.join(", ")
            ));
        }
        let mut out = String::new();
        for i in hits {
            let s = &self.specs[i];
            out.push_str(&format!(
                "{} — {}\n  input: {}\n",
                s.name, s.description, s.input_schema
            ));
        }
        ToolResult::ok(out.trim_end().to_string())
    }
}

/// BM25 over tool documents.
struct Index {
    docs: Vec<HashMap<String, f64>>,
    lengths: Vec<f64>,
    df: HashMap<String, f64>,
    avg: f64,
}

impl Index {
    fn new(specs: &[ToolSpec]) -> Self {
        let mut docs = Vec::with_capacity(specs.len());
        let mut lengths = Vec::with_capacity(specs.len());
        let mut df: HashMap<String, f64> = HashMap::new();
        for s in specs {
            let mut tf: HashMap<String, f64> = HashMap::new();
            let mut n = 0.0;
            // The name counts double: it is the strongest signal.
            let name = words(&s.name);
            let fields = schema_words(&s.input_schema);
            for w in name
                .iter()
                .chain(name.iter())
                .chain(words(&s.description).iter())
                .chain(fields.iter())
            {
                *tf.entry(w.clone()).or_default() += 1.0;
                n += 1.0;
            }
            for w in tf.keys() {
                *df.entry(w.clone()).or_default() += 1.0;
            }
            docs.push(tf);
            lengths.push(n);
        }
        let avg = lengths.iter().sum::<f64>() / lengths.len().max(1) as f64;
        Self {
            docs,
            lengths,
            df,
            avg,
        }
    }

    /// Indices of the best matches, best first.
    fn search(&self, query: &str, limit: usize) -> Vec<usize> {
        const K1: f64 = 1.2;
        const B: f64 = 0.75;
        let n = self.docs.len() as f64;
        let terms = words(query);
        let mut scored: Vec<(usize, f64)> = self
            .docs
            .iter()
            .enumerate()
            .map(|(i, tf)| {
                let score = terms
                    .iter()
                    .filter_map(|t| {
                        let f = *tf.get(t)?;
                        let df = self.df.get(t).copied().unwrap_or(0.0);
                        let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                        let norm = 1.0 - B + B * self.lengths[i] / self.avg.max(1.0);
                        Some(idf * f * (K1 + 1.0) / (f + K1 * norm))
                    })
                    .sum::<f64>();
                (i, score)
            })
            .filter(|(_, s)| *s > 0.0)
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        scored.into_iter().take(limit).map(|(i, _)| i).collect()
    }
}

/// Lowercase words, split on anything that is not a letter or digit, with a crude plural fold.
fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1)
        .map(|w| {
            let w = w.to_lowercase();
            match w.strip_suffix('s') {
                Some(stem) if stem.len() > 2 && !stem.ends_with('s') => stem.to_string(),
                _ => w,
            }
        })
        .collect()
}

fn schema_words(schema: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(props) = schema["properties"].as_object() {
        for (k, v) in props {
            out.extend(words(k));
            if let Some(d) = v["description"].as_str() {
                out.extend(words(d));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, description: &str) -> ToolSpec {
        ToolSpec::new(
            name,
            description,
            json!({"type": "object", "properties": {"repo": {"type": "string"}}}),
        )
    }

    #[test]
    fn bm25_ranks_names_and_descriptions() {
        let specs = [
            spec("github__create_issue", "Open a new issue in a repository."),
            spec("github__list_pulls", "List pull requests."),
            spec("calendar__add_event", "Add an event to the calendar."),
        ];
        let index = Index::new(&specs);
        assert_eq!(index.search("create issue", 5)[0], 0);
        assert_eq!(index.search("pull requests", 5)[0], 1);
        assert_eq!(index.search("calendar events", 5), [2]);
        assert!(index.search("weather", 5).is_empty());
        assert_eq!(namespace("github__list_pulls"), "github");
        assert_eq!(namespace("lookup"), "general");
    }

    #[test]
    fn unwrap_keeps_the_call_id() {
        let c = ToolCall {
            id: "c1".into(),
            name: CALL_TOOL.into(),
            input: json!({"name": "x", "input": "{\"a\":1}"}),
        };
        let u = unwrap_call(&c).unwrap();
        assert_eq!((u.id.as_str(), u.name.as_str()), ("c1", "x"));
        assert_eq!(u.input, json!({"a": 1}));
    }
}
