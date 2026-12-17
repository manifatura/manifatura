//! Accumulates streamed blocks into the final assistant message.

use manifatura_core::{
    Content, ErrorKind, Message, Native, Phase, ProviderError, Response, Role, StopReason,
    TEXT_INPUT, Usage,
};
use serde_json::Value;

pub(crate) enum Block {
    Text {
        text: String,
        phase: Option<Phase>,
    },
    Thinking {
        text: String,
        /// The provider's state for the block, kept as [`Native`] data.
        native: Option<Value>,
    },
    Tool {
        id: String,
        name: String,
        /// JSON arguments, or the raw input of a free-form call.
        args: String,
        /// A free-form call: `args` is text, which the call carries as `{"input": text}`.
        text: bool,
    },
}

#[derive(Default)]
pub(crate) struct Acc {
    pub blocks: Vec<Block>,
    pub usage: Usage,
    pub stop: Option<StopReason>,
}

impl Acc {
    /// Appends text to the last block if it is text, else starts a text block.
    #[cfg(any(feature = "openai", feature = "responses", feature = "vertex"))]
    pub fn text(&mut self, t: &str) {
        match self.blocks.last_mut() {
            Some(Block::Text { text, .. }) => text.push_str(t),
            _ => self.blocks.push(Block::Text {
                text: t.to_string(),
                phase: None,
            }),
        }
    }

    /// Starts a text block for a new message, with its phase, so text after it does not run on
    /// from an earlier message.
    #[cfg(feature = "responses")]
    pub fn message(&mut self, phase: Option<Phase>) {
        self.blocks.push(Block::Text {
            text: String::new(),
            phase,
        });
    }

    #[cfg(any(feature = "openai", feature = "responses"))]
    pub fn thinking(&mut self, t: &str) {
        match self.blocks.last_mut() {
            Some(Block::Thinking { text, .. }) => text.push_str(t),
            _ => self.blocks.push(Block::Thinking {
                text: t.to_string(),
                native: None,
            }),
        }
    }

    #[cfg(any(feature = "openai", feature = "responses", feature = "vertex"))]
    pub fn has_tools(&self) -> bool {
        self.blocks.iter().any(|b| matches!(b, Block::Tool { .. }))
    }

    /// The final response. `end` overrides the stop reason (abort, network failure); with no
    /// stop reason at all, the stream ended early.
    pub fn finish(self, end: Option<StopReason>) -> Response {
        let stop = end.or(self.stop).unwrap_or_else(|| {
            StopReason::Error(ProviderError::new(
                ErrorKind::Network,
                "the stream ended before the response finished",
            ))
        });
        let content = self
            .blocks
            .into_iter()
            .filter_map(|b| match b {
                Block::Text { text, phase } if !text.is_empty() => {
                    Some(Content::Text { text, phase })
                }
                Block::Text { .. } => None,
                Block::Thinking { text, native } => (!text.is_empty() || native.is_some())
                    .then_some(Content::Thinking {
                        text,
                        native: native.map(Native::new),
                    }),
                Block::Tool {
                    id,
                    name,
                    args,
                    text,
                } => Some(Content::ToolCall {
                    id,
                    name,
                    input: if text {
                        serde_json::json!({ TEXT_INPUT: args })
                    } else {
                        parse_args(&args)
                    },
                }),
            })
            .collect();
        Response {
            message: Message::new(Role::Assistant, content),
            stop,
            usage: self.usage,
        }
    }
}

/// Empty arguments mean `{}`. Invalid JSON is kept as a string, which the loop reports back
/// to the model as a tool error.
fn parse_args(args: &str) -> Value {
    if args.trim().is_empty() {
        return Value::Object(Default::default());
    }
    serde_json::from_str(args).unwrap_or_else(|_| Value::String(args.to_string()))
}
