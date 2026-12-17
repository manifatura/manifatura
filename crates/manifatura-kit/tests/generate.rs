use manifatura_core::{Abort, ErrorKind, Message, ModelRequest, OutputFormat, Response};
use manifatura_kit::{GenerateError, generate_json, generate_object, generate_text};
use manifatura_testing::ScriptedProvider;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, PartialEq, Deserialize, JsonSchema)]
struct Triage {
    route: String,
    urgent: bool,
}

#[tokio::test]
async fn generate_object_attaches_schema_and_deserializes() {
    let p = ScriptedProvider::new().text(r#"{"route":"billing","urgent":true}"#);
    let req = ModelRequest::new("m", vec![Message::user("charged twice")]).system("Classify.");
    let out = generate_object::<Triage>(&p, req, Abort::new())
        .await
        .unwrap();
    assert_eq!(
        out.value,
        Triage {
            route: "billing".into(),
            urgent: true
        }
    );
    let sent = p.requests();
    assert_eq!(sent.len(), 1);
    match &sent[0].output {
        Some(OutputFormat::JsonSchema { name, strict, .. }) => {
            assert_eq!(name, "Triage");
            assert!(*strict);
        }
        other => panic!("expected JsonSchema output format, got {other:?}"),
    }
}

#[tokio::test]
async fn generate_json_and_text_handle_invalid_json_errors_and_empty_streams() {
    // 1. Plain generate_text.
    let p = ScriptedProvider::new().text("hello world");
    let resp = generate_text(&p, ModelRequest::new("m", vec![]), Abort::new())
        .await
        .unwrap();
    assert_eq!(resp.message.text(), "hello world");

    // 2. Invalid JSON returns InvalidJson with raw text.
    let p = ScriptedProvider::new().text("not json");
    let err = generate_json::<Triage>(
        &p,
        ModelRequest::new("m", vec![]),
        "triage",
        json!({"type": "object"}),
        Abort::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, GenerateError::InvalidJson { ref raw, .. } if raw == "not json"));

    // 3. Provider error propagates.
    let p = ScriptedProvider::new().with(|_| Response::error(ErrorKind::RateLimited, "429"));
    let err = generate_text(&p, ModelRequest::new("m", vec![]), Abort::new())
        .await
        .unwrap_err();
    assert!(matches!(err, GenerateError::Provider(e) if e.kind == ErrorKind::RateLimited));

    // 4. Stream ending without Done returns EmptyResponse.
    let p = ScriptedProvider::new().ends_after("partial");
    let err = generate_text(&p, ModelRequest::new("m", vec![]), Abort::new())
        .await
        .unwrap_err();
    assert_eq!(err, GenerateError::EmptyResponse);
}
