//! What the model reads for a tool call that failed: manifatura writes none of it, so rho does.

use manifatura::{Hooks, ToolFailure, ToolResult, hook};

/// Words each call that has no result of its tool's own, and starts every error result with `Error: ` on any
/// provider but Anthropic's. OpenAI's APIs have no error mark, so without it the model reads a failure as output.
pub(crate) fn tool_results() -> Hooks {
    Hooks::new().on(|mut e: hook::ToolResult, cx| {
        let marked = !cx
            .status()
            .model
            .as_deref()
            .is_some_and(|model| model.starts_with("anthropic/"));
        async move {
            let mut result = match e.result {
                Ok(result) => result,
                Err(failure) => ToolResult::error(say(&e.call.name, &failure)),
            };
            if marked && result.is_error && !result.output.starts_with(ERROR) {
                result.output = format!("{ERROR}{}", result.output);
            }
            e.result = Ok(result);
            e
        }
    })
}

const ERROR: &str = "Error: ";

/// What the model reads for `failure` of a call to `tool`.
fn say(tool: &str, failure: &ToolFailure) -> String {
    match failure {
        ToolFailure::Unknown { known } => {
            format!("unknown tool `{tool}`; the tools are: {}", known.join(", "))
        }
        ToolFailure::InvalidInput { error: Some(error) } => {
            format!("invalid input for `{tool}`: {error}")
        }
        ToolFailure::InvalidInput { error: None } => format!("invalid input for `{tool}`"),
        // rho's approvals give no reason of their own; a rule's denial says which rule.
        ToolFailure::Denied { reason } if reason.trim().is_empty() => {
            "the user denied this call".into()
        }
        ToolFailure::Denied { reason } => reason.clone(),
        ToolFailure::Panicked { .. } => "the tool panicked".into(),
        ToolFailure::Output { error } => format!("the tool's output could not be read: {error}"),
        ToolFailure::Interrupted => {
            "interrupted before it finished; check what it did before trying again".into()
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::hook::ToolDecision;
    use manifatura::testing::ScriptedProvider;
    use manifatura::{Agent, Runtime, SessionId, Tool};
    use serde_json::{Value, json};

    /// What the model got back for one call to `name`, on `model`, with `deny` denying it.
    async fn result_for(model: &str, name: &str, deny: Option<&str>) -> String {
        let provider = ScriptedProvider::new().call(name, json!({})).text("Done.");
        let tool = Tool::new("look", "Looks.")
            .run_json(json!({"type": "object"}), |_: Value, _| async {
                Ok("seen")
            });
        let deny = deny.map(str::to_owned);
        let agent = Agent::new("x")
            .model(model)
            .tool(tool)
            .on(move |e: hook::ToolCall, _| {
                let deny = deny.clone();
                async move {
                    match deny {
                        Some(reason) => ToolDecision::Deny(reason),
                        None => ToolDecision::Run(e),
                    }
                }
            })
            .hooks(tool_results());
        let rt = Runtime::builder().provider(provider.clone()).build();
        let session = rt.session(&agent, SessionId::from("s"));
        session.prompt("Go").await.unwrap().wait().await.unwrap();
        let last = provider.requests().last().cloned().unwrap();
        last.messages
            .iter()
            .flat_map(|m| &m.content)
            .find_map(|c| match c {
                manifatura::Content::ToolResult { output, .. } => Some(output.clone()),
                _ => None,
            })
            .unwrap()
    }

    #[tokio::test]
    async fn failures_are_worded_and_marked_except_for_anthropic() {
        assert_eq!(
            result_for("openai/gpt", "look", Some("")).await,
            "Error: the user denied this call"
        );
        assert_eq!(
            result_for("anthropic/claude", "look", Some("the policy denies look")).await,
            "the policy denies look"
        );
        assert_eq!(
            result_for("openai/gpt", "missing", None).await,
            "Error: unknown tool `missing`; the tools are: look"
        );
        assert_eq!(result_for("openai/gpt", "look", None).await, "seen");
    }
}
