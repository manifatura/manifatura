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

/// `schema` with its objects closed, as Anthropic's API takes it. What says it allows other keys
/// is left as it is, for the API to answer.
#[cfg(feature = "anthropic")]
pub(crate) fn closed(schema: &Value) -> Value {
    fn close(schema: &mut Value) {
        let Some(s) = schema.as_object_mut() else {
            return;
        };
        if is(s, "object") && s.contains_key("properties") {
            s.entry("additionalProperties").or_insert(json!(false));
        }
        inner(s).for_each(close);
    }
    let mut schema = schema.clone();
    close(&mut schema);
    schema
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

    #[test]
    fn closed_leaves_optional_properties_and_open_objects_alone() {
        let schema = json!({
            "type": "object",
            "properties": {
                "tags": { "type": "object", "additionalProperties": { "type": "string" } },
                "one": { "type": "object", "properties": {} }
            }
        });
        assert_eq!(
            closed(&schema),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "tags": { "type": "object", "additionalProperties": { "type": "string" } },
                    "one": { "type": "object", "properties": {}, "additionalProperties": false }
                }
            })
        );
    }
}
