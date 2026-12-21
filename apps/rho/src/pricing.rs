//! What model calls cost. A provider's own report wins (OpenRouter's); otherwise the call is priced from models.dev's
//! catalog, which rho fetches at start into its cache. Each call's cost is saved in its session as a custom record when
//! the call lands, so totals never change afterwards; a call rho could not price is saved as unknown.
//!
//! Amounts are exact: prices are read from the catalog's decimal text into millionths of a dollar per million tokens,
//! so tokens × price is a cost in picodollars. A price that depends on something rho does not know (a condition it
//! cannot read) leaves the call unpriced rather than guessed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use manifatura::{Entry, ModelCall, Record, SessionId};
use serde_json::{Number, Value, json};

/// The custom record holding a call's cost: `{"cost": <picodollars>}`, or `null` when rho could not price it.
pub(crate) const COST_KIND: &str = "rho.cost";

/// models.dev's catalog of chat models, with the prices of every model in its `cost`.
const CATALOG_URL: &str = "https://models.dev/experimental/v2.0/api.json?type=chat";

/// The catalog's providers rho connects to; the server's are never priced.
const PROVIDERS: [&str; 5] = [
    "anthropic",
    "openai",
    "openrouter",
    "google-vertex",
    "google",
];

/// One price list, in millionths of a dollar per million tokens; `None` where the catalog gives no price.
#[derive(Clone, Debug, Default, PartialEq)]
struct Prices {
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    /// By cache lifetime: `5m`, `1h`, or `""` for a single price.
    cache_write: HashMap<String, u64>,
}

/// A model's prices: the base list, then overrides that hold for some calls, then multipliers.
#[derive(Clone, Debug, Default)]
struct ModelPrices {
    input: Side,
    output: Side,
    multipliers: Vec<(Value, Factor)>,
}

#[derive(Clone, Debug, Default)]
struct Side {
    prices: Prices,
    overrides: Vec<(Value, Prices)>,
}

/// A multiplier, in millionths; `None` when the catalog gives one rho cannot read.
type Factor = Option<u64>;

/// What a call ran with, which conditions read.
struct Facts<'a> {
    /// Its input tokens: fresh, read from the cache and written to it.
    context: u64,
    tier: Option<&'a str>,
    date: chrono::NaiveDate,
}

/// models.dev's prices, by `provider/model`.
#[derive(Default)]
pub(crate) struct Catalog {
    prices: HashMap<String, ModelPrices>,
    gemini: HashMap<String, Vec<String>>,
}

impl Catalog {
    /// The catalog from models.dev's JSON: every provider's models with a `cost`.
    pub(crate) fn parse(json: &str) -> Option<Catalog> {
        let all: Value = serde_json::from_str(json).ok()?;
        let mut catalog = Catalog::default();
        for (provider, entry) in all.as_object()? {
            // Only the providers rho connects to.
            if !PROVIDERS.contains(&provider.as_str()) {
                continue;
            }
            let Some(listed) = entry["models"].as_object() else {
                continue;
            };
            for (id, model) in listed {
                let id = id.strip_suffix("@default").unwrap_or(id);
                if matches!(provider.as_str(), "google-vertex" | "google")
                    && model["type"] == "chat"
                    && crate::provider::gemini_id(id)
                    && !id.starts_with("gemini-robotics-")
                {
                    catalog
                        .gemini
                        .entry(provider.clone())
                        .or_default()
                        .push(id.to_owned());
                }
                if let Some(prices) = model_prices(&model["cost"]) {
                    catalog.prices.insert(format!("{provider}/{id}"), prices);
                }
            }
        }
        for ids in catalog.gemini.values_mut() {
            ids.sort();
            ids.dedup();
        }
        Some(catalog)
    }

    /// What `call` cost in picodollars, by these prices; `None` when the model is not listed or a price it needs is
    /// missing or unreadable.
    fn price(&self, call: &ModelCall) -> Option<u64> {
        self.price_on(call, chrono::Utc::now().date_naive())
    }

    fn price_on(&self, call: &ModelCall, date: chrono::NaiveDate) -> Option<u64> {
        let prices = self.prices.get(&call.model)?;
        let u = &call.usage;
        let facts = Facts {
            context: u.input + u.cache_read + u.cache_write,
            tier: u.tier.as_deref(),
            date,
        };
        let input = prices.input.applied(&facts)?;
        let output = prices.output.applied(&facts)?;
        let mut cost = 0u128;
        let mut add = |tokens: u64, price: Option<u64>| -> Option<()> {
            if tokens > 0 {
                cost += u128::from(tokens) * u128::from(price?);
            }
            Some(())
        };
        add(u.input, input.input)?;
        add(u.output, output.output)?;
        add(u.cache_read, input.cache_read)?;
        let long = u.cache_write_long.min(u.cache_write);
        let write = |ttl: &str| {
            input
                .cache_write
                .get(ttl)
                .or_else(|| input.cache_write.get(""))
                .copied()
        };
        add(u.cache_write - long, write("5m"))?;
        add(long, write("1h"))?;
        // Every multiplier whose condition holds, in order.
        for (when, factor) in &prices.multipliers {
            if holds(when, &facts)? {
                cost = cost * u128::from((*factor)?) / 1_000_000;
            }
        }
        u64::try_from(cost).ok()
    }
}

impl Side {
    /// The prices for a call: the base list with every override whose condition holds laid over it.
    fn applied(&self, facts: &Facts) -> Option<Prices> {
        let mut prices = self.prices.clone();
        for (when, over) in &self.overrides {
            if holds(when, facts)? {
                prices.input = over.input.or(prices.input);
                prices.output = over.output.or(prices.output);
                prices.cache_read = over.cache_read.or(prices.cache_read);
                prices.cache_write.extend(over.cache_write.clone());
            }
        }
        Some(prices)
    }
}

/// A model's `cost` from the catalog; `None` when it has no text prices.
fn model_prices(cost: &Value) -> Option<ModelPrices> {
    let text = cost.get("text")?;
    let side = |name: &str| -> Side {
        let v = &text[name];
        Side {
            prices: prices_of(v, name),
            overrides: v["overrides"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|o| (o["when"].clone(), prices_of(o, name)))
                .collect(),
        }
    };
    let multipliers = cost["multipliers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| (m["when"].clone(), factor_of(&m["factor"])))
        .collect();
    Some(ModelPrices {
        input: side("input"),
        output: side("output"),
        multipliers,
    })
}

/// The prices in `v`, an input or output entry or one of its overrides.
fn prices_of(v: &Value, side: &str) -> Prices {
    let price = v["price"].as_number().and_then(micros);
    let mut prices = Prices::default();
    if side == "input" {
        prices.input = price;
        let cache = &v["cache"];
        prices.cache_read = cache["read"].as_number().and_then(micros);
        match &cache["write"] {
            Value::Number(n) => {
                if let Some(p) = micros(n) {
                    prices.cache_write.insert(String::new(), p);
                }
            }
            Value::Object(by_ttl) => {
                for (ttl, n) in by_ttl {
                    if let Some(p) = n.as_number().and_then(micros) {
                        prices.cache_write.insert(ttl.clone(), p);
                    }
                }
            }
            _ => {}
        }
    } else {
        // A separate reasoning price cannot be applied: reasoning is counted in the output.
        let reasoning = v["reasoning"].as_number().and_then(micros);
        prices.output = price.filter(|p| reasoning.is_none_or(|r| r == *p));
    }
    prices
}

/// A multiplier for text: a number, or `{"text": <number>}`.
fn factor_of(v: &Value) -> Factor {
    match v {
        Value::Number(n) => micros(n),
        Value::Object(by) => by.get("text").and_then(Value::as_number).and_then(micros),
        _ => None,
    }
}

/// Whether `when` holds for a call; `None` when it reads something rho does not know. rho sends no batches and
/// chooses no region, so those conditions read as such.
fn holds(when: &Value, facts: &Facts) -> Option<bool> {
    let Some(conditions) = when.as_object() else {
        return Some(when.is_null());
    };
    for (key, test) in conditions {
        let ok = match key.as_str() {
            "all" => all(test, facts, true)?,
            "any" => all(test, facts, false)?,
            "not" => !holds(test, facts)?,
            "context" => compare(test, &Value::from(facts.context))?,
            "date" => {
                let mut matches = true;
                for (op, bound) in test.as_object()? {
                    let date = bound.as_str()?.parse::<chrono::NaiveDate>().ok()?;
                    matches &= match op.as_str() {
                        "gt" => facts.date > date,
                        "gte" => facts.date >= date,
                        "lt" => facts.date < date,
                        "lte" => facts.date <= date,
                        "equals" => facts.date == date,
                        _ => return None,
                    };
                }
                matches
            }
            "service_tier" | "serviceTier" => {
                compare(test, &facts.tier.map_or(Value::Null, Value::from))?
            }
            "region" => compare(test, &Value::from("global"))?,
            "batch" => compare(test, &Value::from(false))?,
            _ => return None,
        };
        if !ok {
            return Some(false);
        }
    }
    Some(true)
}

fn all(tests: &Value, facts: &Facts, every: bool) -> Option<bool> {
    let mut results = Vec::new();
    for test in tests.as_array()? {
        results.push(holds(test, facts)?);
    }
    Some(if every {
        results.iter().all(|r| *r)
    } else {
        results.iter().any(|r| *r)
    })
}

/// One condition on a value: `equals`, `in`, `gt`, `gte`, `lt`, `lte`.
fn compare(test: &Value, value: &Value) -> Option<bool> {
    let number = |v: &Value| v.as_f64();
    let mut ok = true;
    for (op, against) in test.as_object()? {
        ok &= match op.as_str() {
            "equals" => value == against,
            "in" => against.as_array()?.contains(value),
            "gt" => number(value)? > number(against)?,
            "gte" => number(value)? >= number(against)?,
            "lt" => number(value)? < number(against)?,
            "lte" => number(value)? <= number(against)?,
            _ => return None,
        };
    }
    Some(ok)
}

/// `n` in millionths, read from its decimal text (`0.125`, `1.1`, `2.5e-1`); `None` when it is negative, unreadable or
/// finer than a millionth.
fn micros(n: &Number) -> Option<u64> {
    let text = n.to_string();
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m.to_owned(), e.parse::<i32>().ok()?),
        None => (text, 0),
    };
    if mantissa.starts_with('-') {
        return None;
    }
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((&mantissa, ""));
    let digits: u128 = format!("{whole}{fraction}").parse().ok()?;
    let shift = exponent - fraction.len() as i32 + 6;
    let value = if shift >= 0 {
        digits.checked_mul(10u128.checked_pow(shift as u32)?)?
    } else {
        let div = 10u128.checked_pow((-shift) as u32)?;
        // Finer than a millionth would not be exact.
        if !digits.is_multiple_of(div) {
            return None;
        }
        digits / div
    };
    u64::try_from(value).ok()
}

/// Prices calls and keeps each top-level session's spend, its subagents' included.
#[derive(Clone, Default)]
pub(crate) struct Pricing(Arc<Inner>);

#[derive(Default)]
struct Inner {
    catalog: RwLock<Option<Arc<Catalog>>>,
    /// Providers whose calls are not billed by the token: a ChatGPT plan, a server.
    unbilled: RwLock<HashSet<String>>,
    spend: Mutex<HashMap<SessionId, Spend>>,
}

/// What a session and its subagents spent: the calls priced, and how many could not be.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Spend {
    pub(crate) picodollars: u64,
    pub(crate) unknown: u32,
    pub(crate) calls: u64,
    pub(crate) cached: u64,
    pub(crate) cache_read: u64,
}

impl Spend {
    fn record_call(&mut self, call: &ModelCall) {
        self.calls += 1;
        if call.usage.cache_read > 0 {
            self.cached += 1;
            self.cache_read += call.usage.cache_read;
        }
    }

    fn add(&mut self, cost: Option<u64>) {
        match cost {
            Some(pico) => self.picodollars += pico,
            None => self.unknown += 1,
        }
    }

    /// `$0.42`, with `+` when some calls could not be priced; `None` when there is nothing to show.
    pub(crate) fn label(&self) -> Option<String> {
        if self.picodollars == 0 {
            return (self.unknown > 0).then(|| "$?".into());
        }
        let more = if self.unknown > 0 { "+" } else { "" };
        Some(format!("{}{more}", dollars(self.picodollars)))
    }
}

/// Picodollars as dollars: cents from a dollar up, else as many places as show the amount (`$0.0031`).
pub(crate) fn dollars(pico: u64) -> String {
    let dollars = pico as f64 / 1e12;
    if pico == 0 {
        "$0".into()
    } else if dollars >= 1.0 {
        format!("${dollars:.2}")
    } else if dollars >= 0.01 {
        format!("${dollars:.3}")
    } else {
        format!("${dollars:.4}")
    }
}

/// rho's one pricing: the agent's hook prices with it, the screen shows what it counted.
pub(crate) fn global() -> &'static Pricing {
    static PRICING: std::sync::LazyLock<Pricing> = std::sync::LazyLock::new(Pricing::default);
    &PRICING
}

/// Loads the catalog rho last fetched, then fetches models.dev's again; a failure is logged and the copy kept.
pub(crate) async fn load(dir: PathBuf) {
    if let Some(catalog) = tokio::task::spawn_blocking({
        let dir = dir.clone();
        move || cached(&dir)
    })
    .await
    .ok()
    .flatten()
    {
        global().set_catalog(catalog);
    }
    match fetch(&dir).await {
        Ok(catalog) => global().set_catalog(catalog),
        Err(problem) => tracing::warn!("could not fetch models.dev's prices: {problem}"),
    }
}

impl Pricing {
    pub(crate) fn gemini_models(&self, provider: &str) -> Vec<String> {
        self.0
            .catalog
            .read()
            .unwrap()
            .as_ref()
            .and_then(|catalog| catalog.gemini.get(provider).cloned())
            .unwrap_or_default()
    }

    pub(crate) fn set_catalog(&self, catalog: Catalog) {
        *self.0.catalog.write().unwrap() = Some(Arc::new(catalog));
    }

    /// The providers whose calls cost nothing per token here.
    pub(crate) fn set_unbilled(&self, providers: impl IntoIterator<Item = String>) {
        *self.0.unbilled.write().unwrap() = providers.into_iter().collect();
    }

    /// What `call` cost in picodollars: what the provider reported, nothing for an unbilled provider, else the
    /// catalog's price; `None` when it could not be priced.
    pub(crate) fn cost(&self, call: &ModelCall) -> Option<u64> {
        if let Some(reported) = call.usage.cost {
            return Some(reported);
        }
        let provider = call.model.split_once('/').map_or("", |(p, _)| p);
        if self.0.unbilled.read().unwrap().contains(provider) {
            return Some(0);
        }
        self.0.catalog.read().unwrap().as_ref()?.price(call)
    }

    /// What the session `root` and its subagents spent, as counted so far.
    pub(crate) fn spend(&self, root: &SessionId) -> Spend {
        self.0
            .spend
            .lock()
            .unwrap()
            .get(root)
            .copied()
            .unwrap_or_default()
    }

    /// Counts again what `root` spent, from its records and its subagents' (`sessions`, each one's entries).
    pub(crate) fn recount(&self, root: &SessionId, sessions: &[Vec<Entry>]) {
        let mut spend = Spend::default();
        for entries in sessions {
            for entry in entries {
                if let Record::ModelCall { call } = &entry.record {
                    spend.record_call(call);
                }
            }
            for cost in saved(entries) {
                spend.add(cost);
            }
        }
        self.0.spend.lock().unwrap().insert(root.clone(), spend);
    }

    /// The hook that prices each call as it lands, saves its cost in its session, and counts it for its top-level
    /// session.
    pub(crate) fn hooks(&self) -> manifatura::Hooks {
        let pricing = self.clone();
        manifatura::Hooks::new().on(move |e: manifatura::Event, cx: manifatura::HookCx| {
            let pricing = pricing.clone();
            async move {
                let manifatura::Event::MessageAppended {
                    call: Some(call), ..
                } = e
                else {
                    return;
                };
                let cost = pricing.cost(&call);
                cx.custom(COST_KIND, json!({ "cost": cost }));
                let root = cx
                    .lineage()
                    .map_or_else(|| cx.session_id().clone(), |l| l.root.clone());
                let mut sessions = pricing.0.spend.lock().unwrap();
                let spend = sessions.entry(root).or_default();
                spend.record_call(&call);
                spend.add(cost);
            }
        })
    }
}

/// Each call's cost as saved in `entries`, and `None` for a call that has none saved (an older rho's) or was saved
/// as unknown.
pub(crate) fn saved(entries: &[Entry]) -> Vec<Option<u64>> {
    let calls = entries
        .iter()
        .filter(|e| matches!(e.record, Record::ModelCall { .. }))
        .count();
    let mut costs: Vec<Option<u64>> = entries
        .iter()
        .filter_map(|e| match &e.record {
            Record::Custom { kind, data } if kind == COST_KIND => Some(data["cost"].as_u64()),
            _ => None,
        })
        .collect();
    costs.resize(calls.max(costs.len()), None);
    costs
}

/// Where the catalog is kept between runs, and its ETag beside it.
fn cache_paths(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join("models-dev.json"), dir.join("models-dev.etag"))
}

/// The catalog as last fetched, from rho's cache.
pub(crate) fn cached(dir: &Path) -> Option<Catalog> {
    let (file, _) = cache_paths(dir);
    Catalog::parse(&std::fs::read_to_string(file).ok()?)
}

/// Fetches models.dev's catalog into rho's cache, unless it has not changed since the copy there. The catalog, or why
/// it could not be had.
pub(crate) async fn fetch(dir: &Path) -> Result<Catalog, String> {
    let (file, etag_file) = cache_paths(dir);
    let etag = std::fs::read_to_string(&etag_file).ok();
    // As manifatura's providers do: a fetch may come before any of them made a client.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;
    let mut request = client.get(CATALOG_URL);
    if let Some(etag) = etag.as_deref().filter(|_| file.exists()) {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag.trim());
    }
    let response = request.send().await.map_err(|e| e.to_string())?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return cached(dir).ok_or_else(|| "the cached catalog is unreadable".into());
    }
    if !response.status().is_success() {
        return Err(format!("models.dev answered {}", response.status()));
    }
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = response.text().await.map_err(|e| e.to_string())?;
    let catalog = Catalog::parse(&body).ok_or("models.dev sent an unreadable catalog")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    std::fs::write(&file, &body).map_err(|e| e.to_string())?;
    match etag {
        Some(etag) => std::fs::write(&etag_file, etag).map_err(|e| e.to_string())?,
        None => {
            let _ = std::fs::remove_file(&etag_file);
        }
    }
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::{Timing, Usage};

    #[test]
    fn vertex_catalog_lists_chat_models_even_without_a_price() {
        let catalog = Catalog::parse(r#"{"google":{"models":{"gemini-studio":{"type":"chat"}}},"google-vertex":{"models":{
            "gemini-4-neon":{"type":"chat","cost":{"text":{"input":{"price":1},"output":{"price":2}}}},
            "gemini-4-hydrogen":{"type":"chat"},
            "gemini-4-live-translate":{"type":"audio"},
            "gemini-robotics-er-2-preview":{"type":"chat"},
            "other":{"type":"chat"}
        }}}"#).unwrap();
        assert_eq!(catalog.gemini["google"], ["gemini-studio"]);
        assert_eq!(
            catalog.gemini["google-vertex"],
            ["gemini-4-hydrogen", "gemini-4-neon"]
        );
        assert!(!catalog.prices.contains_key("google/gemini-4-neon"));
        assert!(catalog.prices.contains_key("google-vertex/gemini-4-neon"));
    }

    #[test]
    fn neon_prices_cached_input_before_and_after_the_write_rate_starts() {
        let catalog = Catalog::parse(
            r#"{"google":{"models":{"gemini-4-neon":{"cost":{"text":{
            "input":{"price":3,"cache":{"read":0.15},"overrides":[{
                "when":{"date":{"gte":"2027-01-12"},"not":{"batch":{"equals":true}}},
                "price":3,"cache":{"read":0.15,"write":3.75}
            }]},
            "output":{"price":15}
        }}}}}}"#,
        )
        .unwrap();
        let mut neon = call("google/gemini-4-neon", usage(2303, 53));
        neon.usage.cache_read = 84116;
        let start = "2027-01-12".parse::<chrono::NaiveDate>().unwrap();
        let before = start.pred_opt().unwrap();
        assert_eq!(catalog.price_on(&neon, before), Some(20_321_400_000));
        neon.usage.cache_write = 1;
        assert_eq!(catalog.price_on(&neon, before), None);
        assert_eq!(catalog.price_on(&neon, start), Some(20_325_150_000));
    }

    const CATALOG: &str = r#"{
      "anthropic": { "models": {
        "claude-opus-5-5": { "cost": { "text": {
            "input": { "price": 4, "cache": { "read": 0.2, "write": { "5m": 5, "1h": 8 } } },
            "output": { "price": 20 } },
          "multipliers": [
            { "when": { "service_tier": { "equals": "fast" } }, "factor": { "text": 2 } },
            { "when": { "region": { "equals": "us" } }, "factor": { "text": 1.1 } },
            { "when": { "batch": { "equals": true } }, "factor": { "text": 0.5 } } ] } },
        "claude-haiku-5-5": { "cost": { "text": {
            "input": { "price": 0.1, "cache": { "read": 0.01, "write": { "5m": 0.125, "1h": 0.2 } },
              "overrides": [ { "when": { "context": { "gt": 100000 } }, "price": 0.5,
                               "cache": { "read": 0.05, "write": { "5m": 0.625, "1h": 1 } } } ] },
            "output": { "price": 0.5,
              "overrides": [ { "when": { "context": { "gt": 100000 } }, "price": 2.5 } ] } } } },
        "claude-odd": { "cost": { "text": { "input": { "price": 1 }, "output": { "price": 2 } },
          "multipliers": [ { "when": { "holiday": { "equals": true } }, "factor": 2 } ] } }
      } },
      "openai": { "models": {
        "gpt-5.5": { "cost": { "text": {
            "input": { "price": 5, "cache": { "read": 0.5 } }, "output": { "price": 30 } },
          "multipliers": [
            { "when": { "service_tier": { "equals": "priority" } }, "factor": { "text": 2.5 } },
            { "when": { "not": { "region": { "equals": "global" } } }, "factor": { "text": 1.1 } } ] } }
      } }
    }"#;

    fn call(model: &str, usage: Usage) -> ModelCall {
        ModelCall {
            model: model.into(),
            usage,
            timing: Timing::default(),
            stop: manifatura::StopReason::Stop,
        }
    }

    fn usage(input: u64, output: u64) -> Usage {
        Usage {
            input,
            output,
            ..Usage::default()
        }
    }

    #[test]
    fn prices_read_exactly_in_millionths() {
        let n = |s: &str| micros(&serde_json::from_str(s).unwrap());
        assert_eq!(n("4"), Some(4_000_000));
        assert_eq!(n("0.125"), Some(125_000));
        assert_eq!(n("1.1"), Some(1_100_000));
        assert_eq!(n("2.5e-1"), Some(250_000));
        assert_eq!(n("0.0000001"), None);
        assert_eq!(n("-1"), None);
    }

    #[test]
    fn a_call_is_priced_exactly_in_picodollars() {
        let catalog = Catalog::parse(CATALOG).unwrap();
        let opus = |usage| catalog.price(&call("anthropic/claude-opus-5-5", usage));
        // 1M fresh input at $4 and 1K output at $20 per million.
        assert_eq!(opus(usage(1_000_000, 1_000)), Some(4_020_000_000_000));
        // Cache reads, and writes by lifetime.
        let cached = Usage {
            cache_read: 1_000_000,
            cache_write: 3_000_000,
            cache_write_long: 1_000_000,
            ..Usage::default()
        };
        assert_eq!(
            opus(cached),
            Some((200_000 + 2 * 5_000_000 + 8_000_000) * 1_000_000)
        );
        // Fast mode doubles it; the region and batch rules do not apply.
        let fast = Usage {
            tier: Some("fast".into()),
            ..usage(1_000_000, 0)
        };
        assert_eq!(opus(fast), Some(8_000_000_000_000));
    }

    #[test]
    fn a_long_context_costs_more_and_a_tier_multiplies() {
        let catalog = Catalog::parse(CATALOG).unwrap();
        let haiku = |usage| catalog.price(&call("anthropic/claude-haiku-5-5", usage));
        assert_eq!(haiku(usage(100_000, 0)), Some(100_000 * 100_000));
        assert_eq!(
            haiku(usage(100_001, 1)),
            Some(100_001 * 500_000 + 2_500_000)
        );
        let gpt = |usage| catalog.price(&call("openai/gpt-5.5", usage));
        let priority = Usage {
            tier: Some("priority".into()),
            ..usage(1_000_000, 0)
        };
        // ×2.5 for priority; no region is chosen, so the region rule does not apply.
        assert_eq!(gpt(priority), Some(12_500_000_000_000));
    }

    #[test]
    fn what_cannot_be_priced_is_unknown_not_guessed() {
        let catalog = Catalog::parse(CATALOG).unwrap();
        // A condition rho cannot read.
        assert_eq!(
            catalog.price(&call("anthropic/claude-odd", usage(1, 1))),
            None
        );
        // A model the catalog does not list.
        assert_eq!(
            catalog.price(&call("anthropic/claude-new", usage(1, 1))),
            None
        );
        // A cache write without a price for it.
        let written = Usage {
            cache_write: 10,
            ..Usage::default()
        };
        assert_eq!(catalog.price(&call("openai/gpt-5.5", written)), None);
    }

    #[test]
    fn a_reported_cost_wins_and_an_unbilled_provider_costs_nothing() {
        let pricing = Pricing::default();
        let reported = Usage {
            cost: Some(42),
            ..usage(1, 1)
        };
        assert_eq!(pricing.cost(&call("openrouter/x/y", reported)), Some(42));
        // No catalog yet: unknown.
        assert_eq!(pricing.cost(&call("openai/gpt-5.5", usage(1, 1))), None);
        pricing.set_unbilled(["openai".to_owned()]);
        assert_eq!(pricing.cost(&call("openai/gpt-5.5", usage(1, 1))), Some(0));
    }

    #[test]
    fn spend_shows_dollars_and_marks_what_is_unknown() {
        let mut spend = Spend::default();
        assert_eq!(spend.label(), None);
        spend.add(None);
        assert_eq!(spend.label().as_deref(), Some("$?"));
        let mut spend = Spend::default();
        spend.add(Some(420_000_000_000));
        assert_eq!(spend.label().as_deref(), Some("$0.420"));
        spend.add(None);
        assert_eq!(spend.label().as_deref(), Some("$0.420+"));
        assert_eq!(dollars(3_100_000_000), "$0.0031");
        assert_eq!(dollars(12_345_000_000_000), "$12.35");
    }
}
