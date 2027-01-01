//! Gemini wire format. The hosting provider supplies the URL and authentication.
use crate::acc::{Acc, Block};
use crate::http;
use manifatura_core::{
    Content, Effort, ErrorKind, MediaSource, ModelInfo, ModelRequest, OutputFormat, ProviderError,
    Reasoning, Role, StopReason, StreamEvent, Usage, system_note_text,
};
use serde_json::{Value, json};
use std::collections::HashMap;

pub const MODELS: &[&str] = &[
    "gemini-4-neon",
    "gemini-4-hydrogen",
    "gemini-4-carbon",
    "gemini-4-argon",
    "gemini-3.8-flash",
    "gemini-3.7-flash",
    "gemini-3.6-flash",
    "gemini-3.5-flash",
    "gemini-3.5-flash-lite",
    "gemini-3.1-flash-lite",
    "gemini-3.1-pro-preview",
    "gemini-3-flash-preview",
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
];

fn uses_levels(id: &str) -> bool {
    id.starts_with("gemini-3-") || id.starts_with("gemini-3.") || id.starts_with("gemini-4-")
}

pub fn info(id: &str) -> Option<ModelInfo> {
    use Effort::*;
    if id.contains("-image") || id.contains("-tts") || id.contains("-live") {
        return None;
    }
    if !MODELS.iter().any(|base| {
        id.strip_prefix(base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    }) {
        return None;
    }
    let mut levels = vec![Low, Medium, High];
    if id.starts_with("gemini-2.5-flash") {
        levels.insert(0, Off);
    } else if id.starts_with("gemini-4-neon") || id.starts_with("gemini-4-hydrogen") {
        levels.push(XHigh);
    }
    Some(
        ModelInfo::new(id)
            .images(true)
            .structured_output(true)
            .context_window(1_048_576)
            .max_output(65_536)
            .reasoning(Reasoning::Efforts(levels)),
    )
}

fn media_part(media_type: &str, source: &MediaSource) -> Result<Value, ProviderError> {
    match source {
        MediaSource::Base64(data) => Ok(json!({"inlineData":{"mimeType":media_type,"data":data}})),
        MediaSource::Url(url) => Ok(json!({"fileData":{"mimeType":media_type,"fileUri":url}})),
        _ => Err(ProviderError::new(
            ErrorKind::InvalidRequest,
            "unsupported MediaSource variant",
        )),
    }
}

pub fn body(req: &ModelRequest) -> Result<Value, ProviderError> {
    let mut contents = Vec::new();
    let mut names = HashMap::new();
    for msg in &req.messages {
        let role = if msg.role == Role::Assistant {
            "model"
        } else {
            "user"
        };
        let mut parts: Vec<Value> = Vec::new();
        // What tools returned besides text, for models that take only text in a response.
        let mut after: Vec<Value> = Vec::new();
        let mut first_call = true;
        for block in &msg.content {
            let part = match block {
                Content::Text { text, .. } if msg.role == Role::System => {
                    json!({"text":system_note_text(text)})
                }
                Content::Text { text, .. } => json!({"text":text}),
                Content::Media { media_type, source } => media_part(media_type, source)?,
                Content::Thinking {
                    text,
                    native: Some(n),
                } => {
                    let Some(sig) = n.data["thoughtSignature"].as_str() else {
                        continue;
                    };
                    if n.data["previous"] == true {
                        if let Some(part) = parts.last_mut() {
                            part["thoughtSignature"] = json!(sig);
                        }
                        continue;
                    }
                    json!({"thought":true,"text":text,"thoughtSignature":sig})
                }
                Content::ToolCall { id, name, input } => {
                    names.insert(id, name);
                    let mut part = json!({"functionCall":{"name":name,"args":input}});
                    // Imported history has no Google signature. A real signature below replaces this.
                    if first_call && uses_levels(&req.model) {
                        part["thoughtSignature"] = json!("skip_thought_signature_validator");
                    }
                    first_call = false;
                    part
                }
                Content::ToolResult {
                    call_id,
                    output,
                    is_error,
                    media,
                } => {
                    let mut media = media
                        .iter()
                        .map(|m| media_part(&m.media_type, &m.source))
                        .collect::<Result<Vec<_>, _>>()?;
                    let Some(name) = names.get(call_id) else {
                        parts.push(json!({"text":output}));
                        parts.append(&mut media);
                        continue;
                    };
                    let response = if *is_error {
                        json!({"error":output})
                    } else {
                        json!({"output":output})
                    };
                    let mut part = json!({"functionResponse":{"name":name,"response":response}});
                    if uses_levels(&req.model) && !media.is_empty() {
                        part["functionResponse"]["parts"] = json!(media);
                    } else if !media.is_empty() {
                        let of = output.lines().next().unwrap_or_default();
                        after.push(json!({"text":format!("Returned by {name}: {of}")}));
                        after.append(&mut media);
                    }
                    part
                }
                _ => continue,
            };
            parts.push(part);
        }
        parts.append(&mut after);
        if !parts.is_empty() {
            contents.push(json!({"role":role,"parts":parts}));
        }
    }
    let mut body = json!({"contents":contents});
    if !req.system.is_empty() {
        body["systemInstruction"] = json!({"parts":[{"text":req.system}]});
    }
    if !req.tools.is_empty() {
        let tools:Vec<_> = req.tools.iter().map(|t| json!({"name":t.name,"description":t.description,"parametersJsonSchema":t.input_schema})).collect();
        body["tools"] = json!([{"functionDeclarations":tools}]);
        if !req.tool_choice.is_auto() {
            body["toolConfig"] = json!({"functionCallingConfig":{"mode":"NONE"}});
        }
    }
    if let Some(max) = req.max_tokens {
        body["generationConfig"]["maxOutputTokens"] = json!(max);
    }
    if let Some(effort) = req.reasoning
        && info(&req.model).is_some_and(|m| m.reasoning.accepts(effort))
    {
        let config = if uses_levels(&req.model) {
            json!({"includeThoughts":true,"thinkingLevel":effort.as_str().to_uppercase()})
        } else {
            let budget = match effort {
                Effort::Off => 0,
                Effort::Low => 1024,
                Effort::Medium => 8192,
                _ => 16384,
            };
            json!({"includeThoughts":budget!=0,"thinkingBudget":budget})
        };
        body["generationConfig"]["thinkingConfig"] = config;
    }
    if let Some(output) = &req.output {
        match output {
            OutputFormat::JsonObject => {
                body["generationConfig"]["responseMimeType"] = json!("application/json");
            }
            OutputFormat::JsonSchema { schema, .. } => {
                body["generationConfig"]["responseMimeType"] = json!("application/json");
                body["generationConfig"]["responseJsonSchema"] = schema.clone();
            }
            _ => {
                return Err(ProviderError::new(
                    ErrorKind::InvalidRequest,
                    "unsupported OutputFormat variant",
                ));
            }
        }
    }
    Ok(body)
}

pub fn chunk(
    data: &str,
    acc: &mut Acc,
    events: &mut Vec<StreamEvent>,
    turn: usize,
) -> Result<(), ProviderError> {
    let v: Value = serde_json::from_str(data)
        .map_err(|e| ProviderError::new(ErrorKind::Other, format!("invalid Gemini event: {e}")))?;
    if !v["error"].is_null() {
        return Err(http::classify(
            v["error"]["code"].as_u64().unwrap_or(0) as u16,
            &v.to_string(),
        ));
    }
    if let Some(reason) = v["promptFeedback"]["blockReason"].as_str() {
        return Err(ProviderError::new(
            ErrorKind::InvalidRequest,
            format!("Gemini blocked prompt: {reason}"),
        ));
    }
    if let Some(u) = v["usageMetadata"].as_object() {
        let count = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or_default();
        let cache_read = count("cachedContentTokenCount");
        acc.usage = Usage {
            input: count("promptTokenCount").saturating_sub(cache_read),
            output: count("candidatesTokenCount") + count("thoughtsTokenCount"),
            cache_read,
            ..Usage::default()
        };
    }
    let candidate = &v["candidates"][0];
    for part in candidate["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let sig = part["thoughtSignature"].as_str();
        if let Some(call) = part["functionCall"].as_object() {
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ProviderError::new(ErrorKind::Other, "missing Gemini function name")
                })?
                .to_owned();
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("gemini_{turn}_{}", acc.blocks.len()));
            events.push(StreamEvent::ToolCallStarted {
                id: id.clone(),
                name: name.clone(),
            });
            acc.blocks.push(Block::Tool {
                id,
                name,
                args: call.get("args").map(Value::to_string).unwrap_or_default(),
                text: false,
            });
        } else if let Some(text) = part["text"].as_str() {
            if part["thought"] == true {
                events.push(StreamEvent::ReasoningDelta(text.into()));
                acc.blocks.push(Block::Thinking {
                    text: text.into(),
                    native: sig.map(|s| json!({"thoughtSignature":s})),
                });
                continue;
            }
            if !text.is_empty() {
                if !matches!(acc.blocks.last(), Some(Block::Text { .. })) {
                    events.push(StreamEvent::MessageStarted { phase: None });
                }
                events.push(StreamEvent::TextDelta(text.into()));
                acc.text(text);
            }
        }
        // A hidden native block closes the signed part. This also handles a signature
        // sent alone after the final text delta, without changing public Content variants.
        if let Some(sig) = sig {
            acc.blocks.push(Block::Thinking {
                text: String::new(),
                native: Some(json!({"previous":true,"thoughtSignature":sig})),
            });
        }
    }
    if let Some(reason) = candidate["finishReason"].as_str() {
        acc.stop = Some(match reason {
            "STOP" if acc.has_tools() => StopReason::ToolUse,
            "STOP" if acc.blocks.iter().any(|b| matches!(b, Block::Text { .. })) => {
                StopReason::Stop
            }
            "MAX_TOKENS" if acc.has_tools() => {
                return Err(ProviderError::new(
                    ErrorKind::OutputLimit,
                    "Gemini truncated a tool call",
                ));
            }
            "MAX_TOKENS" => StopReason::Length,
            _ => {
                return Err(ProviderError::new(
                    ErrorKind::Other,
                    format!("Gemini returned no usable answer: {reason}"),
                ));
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura_core::Message;

    #[test]
    fn structured_output_and_media_serialize_for_gemini_and_vertex() {
        let schema = json!({"type": "object", "properties": {"score": {"type": "integer"}}});
        let req = ModelRequest::new(
            "gemini-2.5-pro",
            vec![Message::new(
                Role::User,
                vec![
                    Content::image("image/png", "AAAA"),
                    Content::media_url("application/pdf", "gs://bucket/spec.pdf"),
                    Content::media("audio/mp3", "SUQz"),
                ],
            )],
        )
        .output(OutputFormat::json_schema("score", schema.clone()));
        let b = body(&req).unwrap();
        assert_eq!(
            b["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(b["generationConfig"]["responseJsonSchema"], schema);
        let parts = b["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["fileData"]["fileUri"], "gs://bucket/spec.pdf");
        assert_eq!(parts[2]["inlineData"]["mimeType"], "audio/mp3");
    }

    /// A batch of two calls, whose first result holds an image.
    fn with_tool_image(model: &str, is_error: bool) -> ModelRequest {
        let call = |id: &str| Content::ToolCall {
            id: id.into(),
            name: "read".into(),
            input: json!({}),
        };
        let result =
            |id: &str, output: &str, media: Vec<manifatura_core::Media>| Content::ToolResult {
                call_id: id.into(),
                output: output.into(),
                is_error: is_error && !media.is_empty(),
                media,
            };
        let image = manifatura_core::Media::base64("image/png", "iVBO");
        ModelRequest::new(
            model,
            vec![
                Message::user("look"),
                Message::new(Role::Assistant, vec![call("c1"), call("c2")]),
                Message::new(
                    Role::Tool,
                    vec![
                        result("c1", "a.png: PNG image.", vec![image]),
                        result("c2", "text", vec![]),
                    ],
                ),
            ],
        )
    }

    #[test]
    fn an_image_a_tool_returned_goes_where_the_model_takes_it() {
        let image = json!({"inlineData":{"mimeType":"image/png","data":"iVBO"}});
        let new = body(&with_tool_image("gemini-3-pro", false)).unwrap();
        let parts = new["contents"][2]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["functionResponse"]["parts"], json!([image]));
        assert_eq!(parts.len(), 2);

        let old = body(&with_tool_image("gemini-2.5-pro", false)).unwrap();
        let parts = old["contents"][2]["parts"].as_array().unwrap();
        assert!(parts[0]["functionResponse"].get("parts").is_none());
        assert_eq!(parts[1]["functionResponse"]["response"]["output"], "text");
        assert_eq!(parts[2]["text"], "Returned by read: a.png: PNG image.");
        assert_eq!(parts[3], image);
    }
}
