//! Naming tools in rules and lists: the name a tool from an MCP server goes by, and patterns
//! that name tools.

use manifatura_core::Tool;

/// The name rules and lists use for a tool from an MCP server, `mcp__<server>__<tool>`, whatever
/// name the model calls it by; `None` for any other tool.
pub fn tool_alias(tool: &Tool) -> Option<String> {
    tool.remote_origin()
        .map(|(server, name)| format!("mcp__{server}__{name}"))
}

/// Whether `pattern` names `tool`, by the name the model calls it or by its [`tool_alias`]. A `*`
/// matches any run of characters, so `mcp__github__*` names one server's tools and `*` every tool.
pub fn tool_matches(pattern: &str, tool: &Tool) -> bool {
    name_matches(pattern, tool.name(), tool_alias(tool).as_deref())
}

/// Whether `pattern` names a tool called `name`, or known as `alias` too.
pub fn name_matches(pattern: &str, name: &str, alias: Option<&str>) -> bool {
    glob(pattern, name) || alias.is_some_and(|alias| glob(pattern, alias))
}

/// `*` matches any run of characters; everything else matches itself.
fn glob(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if name.len() < first.len() + last.len() || !name.starts_with(first) || !name.ends_with(last) {
        return false;
    }
    let mut rest = &name[first.len()..name.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_by_name_or_alias() {
        assert!(glob("mcp__github__*", "mcp__github__issues"));
        assert!(glob("*", ""));
        assert!(glob("a*b*c", "a-b-c"));
        assert!(!glob("a*a", "a"));
        assert!(!glob("mcp__github__*", "mcp__gitlab__x"));
        assert!(name_matches(
            "mcp__exa__*",
            "exa__search",
            Some("mcp__exa__search")
        ));
        assert!(!name_matches("mcp__exa__*", "exa__search", None));
    }

    #[test]
    fn an_mcp_tool_is_named_by_its_server_and_original_name() {
        let tool = Tool::new("lookup", "x")
            .run_json(serde_json::json!({"type":"object"}), |_, _| async {
                Ok("")
            })
            .with_remote_origin("srv", "find");
        assert_eq!(tool_alias(&tool).as_deref(), Some("mcp__srv__find"));
        assert!(tool_matches("mcp__srv__*", &tool));
        assert!(tool_matches("lookup", &tool));
    }
}
