//! A ready-made token [`Estimator`]: give it to an agent with
//! [`Agent::estimator`](manifatura_core::Agent::estimator).

use manifatura_core::{Content, Estimator, Message, ToolSpec};

/// Counts tokens from characters: about 3.5 characters a token, for English, code and JSON
/// alike; 6 000 tokens an image; 4 tokens of framing a message.
///
/// ```
/// use manifatura_core::Agent;
/// use manifatura_kit::tokens::Chars;
///
/// let agent = Agent::new("You help.").estimator(Chars);
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Chars;

impl Estimator for Chars {
    fn message(&self, m: &Message) -> u64 {
        let chars: usize = m
            .content
            .iter()
            .map(|c| match c {
                Content::Text { text, .. } => text.len(),
                Content::Thinking { text, .. } => text.len(),
                Content::ToolCall { name, input, .. } => name.len() + input.to_string().len(),
                Content::ToolResult { output, media, .. } => {
                    output.len() + media.len() * IMAGE_CHARS
                }
                Content::Media { .. } => IMAGE_CHARS,
                // Effort changes, and kinds of content added later.
                _ => 0,
            })
            .sum();
        tokens(chars) + 4
    }

    fn prompt(&self, system: &str, tools: &[ToolSpec]) -> u64 {
        let tools: usize = tools
            .iter()
            .map(|t| t.name.len() + t.description.len() + t.input_schema.to_string().len())
            .sum();
        tokens(system.len() + tools)
    }
}

/// An image's 6 000 tokens, as characters.
const IMAGE_CHARS: usize = 21_000;

fn tokens(chars: usize) -> u64 {
    // 3.5 characters a token, rounded up.
    (chars as u64 * 2).div_ceil(7)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_about_three_and_a_half_characters_a_token() {
        assert_eq!(Chars.message(&Message::user("x".repeat(70))), 24);
        assert_eq!(Chars.prompt(&"x".repeat(7), &[]), 2);
    }
}
