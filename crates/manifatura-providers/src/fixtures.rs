//! What the providers' tests share.

use manifatura_core::{Content, Media, Message, ModelRequest, Role};
use serde_json::json;

/// A batch of two calls to one tool, each of which returned an image.
pub(crate) fn with_tool_images(model: &str, is_error: bool) -> ModelRequest {
    let call = |id: &str| Content::ToolCall {
        id: id.into(),
        name: "read".into(),
        input: json!({}),
    };
    let result = |id: &str, output: &str, data: &str| Content::ToolResult {
        call_id: id.into(),
        output: output.into(),
        is_error,
        media: vec![Media::base64("image/png", data)],
    };
    let results = vec![result("c1", "a.png", "AAAA"), result("c2", "b.png", "BBBB")];
    ModelRequest::new(
        model,
        vec![
            Message::user("look"),
            Message::new(Role::Assistant, vec![call("c1"), call("c2")]),
            Message::new(Role::Tool, results),
        ],
    )
}
