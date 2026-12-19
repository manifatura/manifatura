//! What the model reads for a tool call that failed: kit words it, with rho's own word for a denial and the
//! error mark OpenAI's APIs lack.

use manifatura::{Hooks, ToolFailure, ToolResult, hook, kit};

/// Words each call that has no result of its tool's own, and starts every error result with `Error: ` on any
/// provider but Anthropic's. OpenAI's APIs have no error mark, so without it the model reads a failure as output.
pub(crate) fn tool_results() -> Hooks {
    Hooks::new()
        // rho's approvals give no reason of their own: a denial without one is the user's.
        .on(|mut e: hook::ToolResult, _cx| async move {
            if matches!(&e.result, Err(ToolFailure::Denied { reason }) if reason.trim().is_empty())
            {
                e.result = Ok(ToolResult::error("the user denied this call"));
            }
            e
        })
        .and(kit::tool_failures())
        .on(|mut e: hook::ToolResult, cx| {
            let marked = !cx
                .status()
                .model
                .as_deref()
                .is_some_and(|model| model.starts_with("anthropic/"));
            async move {
                if let Ok(result) = &mut e.result
                    && marked
                    && result.is_error
                    && !result.output.starts_with(ERROR)
                {
                    result.output = format!("{ERROR}{}", result.output);
                }
                e
            }
        })
}

const ERROR: &str = "Error: ";

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::actions::{Actions, Authorization, Authorize, MemoryJournal};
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
            .on(move |_: Authorize, _| {
                let deny = deny.clone();
                async move {
                    match deny {
                        Some(reason) => Authorization::Deny(reason),
                        None => Authorization::Allow,
                    }
                }
            })
            .hooks(tool_results());
        let rt = Runtime::builder()
            .runner(Actions::new(MemoryJournal::new()))
            .provider(provider.clone())
            .build();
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
