//! JSON Schemas in the form the APIs that enforce one ask for.

use serde_json::{Map, Value, json};

/// `schema` as OpenAI's strict mode takes it, or `None` when it can't say the same there.
///
/// Strict mode wants every object closed and every property required. A property that may be
/// `null` can be required without a loss: the model writes `null` where it would leave it out.
/// One that may only be left out can't, nor can an object of any keys or a value of any type.
#[cfg(any(feature = "openai", feature = "responses"))]
pub(crate) fn strict(schema: &Value) -> Option<Value> {
    let mut schema = schema.clone();
    make_strict(&mut schema).then_some(schema)
}

#[cfg(any(feature = "openai", feature = "responses"))]
fn make_strict(schema: &mut Value) -> bool {
    let Some(s) = schema.as_object_mut() else {
        // `true`: anything goes.
        return false;
    };
    // Exactly one of the choices fits, or some do: the model picks one either way.
    if let Some(choices) = s.remove("oneOf") {
        s.insert("anyOf".into(), choices);
    }
    let says_what = ["type", "enum", "const", "anyOf", "$ref"];
    if !says_what.iter().any(|k| s.contains_key(*k)) || s.contains_key("prefixItems") {
        return false;
    }
    if is(s, "object") {
        let open = !matches!(
            s.get("additionalProperties"),
            None | Some(Value::Bool(false))
        );
        let Some(properties) = s.get("properties").and_then(Value::as_object) else {
            return false;
        };
        let required = |name: &String| {
            let list = s.get("required").and_then(Value::as_array);
            list.is_some_and(|r| r.iter().any(|r| r == name))
        };
        if open || !properties.iter().all(|(n, p)| required(n) || nullable(p)) {
            return false;
        }
        s["required"] = properties.keys().cloned().collect();
        s.insert("additionalProperties".into(), json!(false));
    }
    if is(s, "array") && !s.contains_key("items") {
        return false;
    }
    inner(s).all(make_strict)
}

/// `schema` as Anthropic's API takes it, or why it can't say the same there.
///
/// Every object is closed, `oneOf` becomes `anyOf`, and a limit the API refuses, such as
/// `minimum`, moves into the description, where the model still reads it. The API has no mode that
/// takes a schema without enforcing it, so an object of any keys, a tuple or a value of any type
/// is an error that names where it is.
#[cfg(feature = "anthropic")]
pub(crate) fn enforceable(schema: &Value) -> Result<Value, String> {
    let mut schema = schema.clone();
    make_enforceable(&mut schema, "the output")?;
    Ok(schema)
}

#[cfg(feature = "anthropic")]
fn make_enforceable(schema: &mut Value, at: &str) -> Result<(), String> {
    let refuse = |what: &str| Err(format!("{at} {what}, which Anthropic's API can't enforce"));
    let Some(s) = schema.as_object_mut() else {
        return refuse("takes a value of any type");
    };
    // Exactly one of the choices fits, or some do: the model picks one either way.
    if !s.contains_key("anyOf")
        && let Some(choices) = s.remove("oneOf")
    {
        s.insert("anyOf".into(), choices);
    }
    let says_what = ["type", "enum", "const", "anyOf", "allOf", "$ref"];
    if !says_what.iter().any(|k| s.contains_key(*k)) {
        return refuse("takes a value of any type");
    }
    if s.contains_key("prefixItems") {
        return refuse("is a tuple");
    }
    if s.contains_key("patternProperties")
        || !matches!(
            s.get("additionalProperties"),
            None | Some(Value::Bool(false))
        )
    {
        return refuse("is an object of any keys");
    }
    // Closed, the parts of an `allOf` would each refuse the others' properties.
    if let Some(parts) = s.get("allOf").and_then(Value::as_array)
        && (is(s, "object") || parts.len() > 1 && parts.iter().any(is_object))
    {
        return refuse("combines objects with `allOf`");
    }
    if is(s, "object") && s.contains_key("anyOf") && !spread(s) {
        return refuse("has both properties and choices that don't combine");
    }
    if is(s, "object") {
        s.insert("additionalProperties".into(), json!(false));
    }
    limits_to_description(s);

    for (key, value) in s.iter_mut() {
        match (key.as_str(), value) {
            ("properties" | "$defs" | "definitions", Value::Object(m)) => {
                for (name, inner) in m {
                    make_enforceable(inner, &format!("{at}.{name}"))?;
                }
            }
            ("anyOf" | "allOf", Value::Array(choices)) => {
                for choice in choices {
                    make_enforceable(choice, at)?;
                }
            }
            ("items", inner) => make_enforceable(inner, &format!("{at}[]"))?,
            _ => {}
        }
    }
    Ok(())
}

/// Moves an object's own properties into each of its choices, as a flattened enum has them side
/// by side and the API takes no `anyOf` next to `properties`. `false` when a choice isn't a plain
/// object, or has a property of the same name.
#[cfg(feature = "anthropic")]
fn spread(s: &mut Map<String, Value>) -> bool {
    let own = s.get("properties").and_then(Value::as_object).cloned();
    let own = own.unwrap_or_default();
    let required = s.get("required").and_then(Value::as_array).cloned();
    let required = required.unwrap_or_default();
    let Some(choices) = s.get_mut("anyOf").and_then(Value::as_array_mut) else {
        return false;
    };
    for choice in choices {
        let Some(c) = choice.as_object_mut() else {
            return false;
        };
        let nested = ["anyOf", "oneOf", "allOf", "$ref"];
        if c.get("type") != Some(&json!("object")) || nested.iter().any(|k| c.contains_key(*k)) {
            return false;
        }
        let properties = c.entry("properties").or_insert_with(|| json!({}));
        let Some(properties) = properties.as_object_mut() else {
            return false;
        };
        if own.keys().any(|name| properties.contains_key(name)) {
            return false;
        }
        properties.extend(own.clone());
        let list = c.entry("required").or_insert_with(|| json!([]));
        let Some(list) = list.as_array_mut() else {
            return false;
        };
        list.extend(required.iter().cloned());
    }
    for key in ["type", "properties", "required", "additionalProperties"] {
        s.remove(key);
    }
    true
}

/// Moves the limits Anthropic's API refuses into the description, as its own SDKs do.
#[cfg(feature = "anthropic")]
fn limits_to_description(s: &mut Map<String, Value>) {
    const REFUSED: [&str; 12] = [
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "maxItems",
        "uniqueItems",
        "contains",
        "minContains",
        "maxContains",
        "minProperties",
        "maxProperties",
    ];
    const FORMATS: [&str; 10] = [
        "date-time",
        "time",
        "date",
        "duration",
        "email",
        "hostname",
        "uri",
        "ipv4",
        "ipv6",
        "uuid",
    ];
    let refused = |key: &str, value: &Value| match key {
        "minItems" => !matches!(value.as_u64(), Some(0 | 1)),
        "format" => !value.as_str().is_some_and(|f| FORMATS.contains(&f)),
        _ => REFUSED.contains(&key),
    };
    let mut limits = Vec::new();
    s.retain(|key, value| {
        let refused = refused(key, value);
        if refused {
            let value = value.as_str().map_or(value.to_string(), String::from);
            limits.push(format!("{key}: {value}"));
        }
        !refused
    });
    if limits.is_empty() {
        return;
    }
    let limits = format!("{{{}}}", limits.join(", "));
    let description = match s.get("description").and_then(Value::as_str) {
        Some(d) => format!("{d}\n\n{limits}"),
        None => limits,
    };
    s.insert("description".into(), description.into());
}

#[cfg(feature = "anthropic")]
fn is_object(schema: &Value) -> bool {
    schema.as_object().is_some_and(|s| is(s, "object"))
}

/// Whether the schema's `type` is `kind`, or `kind` among others such as `null`.
fn is(schema: &Map<String, Value>, kind: &str) -> bool {
    match schema.get("type") {
        Some(Value::Array(kinds)) => kinds.iter().any(|k| k == kind),
        Some(k) => k == kind,
        None => false,
    }
}

#[cfg(any(feature = "openai", feature = "responses"))]
fn nullable(schema: &Value) -> bool {
    let Some(s) = schema.as_object() else {
        return false;
    };
    let choice = |k: &str| s.get(k).and_then(Value::as_array);
    is(s, "null")
        || choice("enum").is_some_and(|values| values.contains(&Value::Null))
        || ["anyOf", "oneOf"]
            .iter()
            .filter_map(|k| choice(k))
            .any(|choices| choices.iter().any(nullable))
}

/// The schemas directly inside `schema`.
#[cfg(any(feature = "openai", feature = "responses"))]
fn inner(schema: &mut Map<String, Value>) -> impl Iterator<Item = &mut Value> {
    schema
        .iter_mut()
        .flat_map(|(key, value)| -> Box<dyn Iterator<Item = &mut Value>> {
            match (key.as_str(), value) {
                ("properties" | "$defs" | "definitions", Value::Object(m)) => {
                    Box::new(m.values_mut())
                }
                ("anyOf" | "oneOf" | "allOf" | "prefixItems", Value::Array(a)) => {
                    Box::new(a.iter_mut())
                }
                ("items", value) => Box::new(std::iter::once(value)),
                _ => Box::new(std::iter::empty()),
            }
        })
}

#[cfg(all(test, feature = "openai", feature = "responses", feature = "anthropic"))]
mod tests {
    use std::collections::BTreeMap;

    use manifatura_core::schema_for;
    use schemars::JsonSchema;

    use super::*;

    #[test]
    fn strict_closes_every_object_and_requires_every_property() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "note": { "type": ["string", "null"] },
                "owner": {
                    "type": ["object", "null"],
                    "properties": { "id": { "type": "integer", "format": "uint32" } },
                    "required": ["id"]
                },
                "steps": { "type": "array", "items": { "oneOf": [
                    { "type": "object", "properties": { "kind": { "const": "stop", "type": "string" } }, "required": ["kind"] },
                    { "type": "null" }
                ] } }
            },
            "required": ["name", "steps"]
        });
        assert_eq!(
            strict(&schema).unwrap(),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": { "type": "string" },
                    "note": { "type": ["string", "null"] },
                    "owner": {
                        "type": ["object", "null"],
                        "additionalProperties": false,
                        "properties": { "id": { "type": "integer", "format": "uint32" } },
                        "required": ["id"]
                    },
                    "steps": { "type": "array", "items": { "anyOf": [
                        { "type": "object", "additionalProperties": false, "properties": { "kind": { "const": "stop", "type": "string" } }, "required": ["kind"] },
                        { "type": "null" }
                    ] } }
                },
                "required": ["name", "note", "owner", "steps"]
            })
        );
    }

    #[test]
    fn what_strict_cannot_say_is_left_to_the_plain_mode() {
        let of = |property: Value, required: Value| json!({ "type": "object", "properties": { "p": property }, "required": required });
        for schema in [
            // A list that may be left out, but not null.
            of(
                json!({ "type": "array", "items": { "type": "string" }, "default": [] }),
                json!([]),
            ),
            // Any keys, any value, any object, any items.
            of(
                json!({ "type": "object", "additionalProperties": { "type": "string" } }),
                json!(["p"]),
            ),
            of(json!(true), json!(["p"])),
            of(json!({ "description": "anything" }), json!(["p"])),
            of(json!({ "type": "object" }), json!(["p"])),
            of(json!({ "type": "array" }), json!(["p"])),
            of(
                json!({ "type": "array", "prefixItems": [{ "type": "string" }], "items": { "type": "string" } }),
                json!(["p"]),
            ),
            json!({ "type": "object", "properties": {}, "additionalProperties": true }),
        ] {
            assert_eq!(strict(&schema), None, "{schema}");
        }
    }

    /// What the API's documented rules refuse in `schema`, which is all a test can know of them.
    fn assert_documented(schema: &Value) {
        let s = schema.as_object().expect("a schema object");
        for key in s.keys() {
            let known = [
                "type",
                "properties",
                "required",
                "additionalProperties",
                "items",
                "enum",
                "const",
                "anyOf",
                "description",
                "default",
                "minLength",
                "maxLength",
            ];
            assert!(known.contains(&key.as_str()), "{key} in {schema}");
        }
        if is(s, "object") {
            assert_eq!(s["additionalProperties"], json!(false), "{schema}");
        }
        if let Some(choices) = s.get("anyOf") {
            assert!(!s.contains_key("type") && !s.contains_key("properties"));
            choices
                .as_array()
                .unwrap()
                .iter()
                .for_each(assert_documented);
        }
        if let Some(p) = s.get("properties") {
            p.as_object().unwrap().values().for_each(assert_documented);
        }
        if let Some(items) = s.get("items") {
            assert_documented(items);
        }
    }

    #[test]
    #[allow(dead_code)]
    fn derived_types_become_what_anthropic_documents() {
        #[derive(JsonSchema)]
        struct Empty {}

        #[derive(JsonSchema)]
        #[serde(tag = "kind")]
        enum Tagged {
            /// Goes on.
            Go { steps: u32 },
            /// Stops.
            Stop,
        }

        #[derive(JsonSchema)]
        enum External {
            Count(u8),
            Named { name: String },
            None,
        }

        #[derive(JsonSchema)]
        enum Documented {
            /// The first.
            One,
            /// The second.
            Two,
        }

        #[derive(JsonSchema)]
        struct Flattened {
            name: String,
            #[serde(flatten)]
            tagged: Tagged,
        }

        #[derive(JsonSchema)]
        struct All {
            /// How many.
            count: u8,
            size: Option<usize>,
            ratio: f64,
            letter: char,
            three: [i64; 3],
            #[serde(default)]
            tags: Vec<String>,
            empty: Empty,
            tagged: Option<Tagged>,
            external: Vec<External>,
            documented: Documented,
            flattened: Flattened,
        }

        for schema in [
            schema_for::<All>(),
            schema_for::<Tagged>(),
            schema_for::<Flattened>(),
            schema_for::<Empty>(),
        ] {
            assert_documented(&enforceable(&schema).unwrap());
        }

        let all = enforceable(&schema_for::<All>()).unwrap();
        assert_eq!(
            all["properties"]["count"],
            json!({
                "type": "integer",
                "description": "How many.\n\n{format: uint8, maximum: 255, minimum: 0}"
            })
        );
        let flattened = &all["properties"]["flattened"];
        assert_eq!(flattened.as_object().unwrap().len(), 1, "{flattened}");
        for choice in flattened["anyOf"].as_array().unwrap() {
            assert_eq!(choice["properties"]["name"], json!({ "type": "string" }));
            let required = choice["required"].as_array().unwrap();
            assert!(required.contains(&json!("name")) && required.contains(&json!("kind")));
        }
    }

    #[test]
    #[allow(dead_code)]
    fn what_anthropic_cannot_enforce_is_named() {
        #[derive(JsonSchema)]
        struct Of<T> {
            list: Vec<Inner<T>>,
        }
        #[derive(JsonSchema)]
        struct Inner<T> {
            field: T,
        }
        for (schema, why) in [
            (
                schema_for::<Of<BTreeMap<String, String>>>(),
                "is an object of any keys",
            ),
            (schema_for::<Of<(String, i64)>>(), "is a tuple"),
            (schema_for::<Of<Value>>(), "takes a value of any type"),
        ] {
            let e = enforceable(&schema).unwrap_err();
            assert!(
                e.starts_with(&format!("the output.list[].field {why}")),
                "{e}"
            );
        }
    }

    #[test]
    fn limits_and_formats_anthropic_takes_are_kept() {
        let schema = json!({
            "type": "object",
            "properties": {
                "at": { "type": "string", "format": "date-time" },
                "some": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                // Names of properties, not limits.
                "minimum": { "type": "string" },
                "format": { "type": "string" }
            },
            "additionalProperties": false
        });
        assert_eq!(enforceable(&schema).unwrap(), schema);
    }
}
