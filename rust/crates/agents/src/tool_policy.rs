use paseo_plugin::McpToolIdentity;
use paseo_protocol::types::{ToolPolicy, ToolRef, UnmatchedPermission};

pub(crate) const DEFAULT_DENY_MESSAGE: &str = "This request was refused automatically: no person is available to approve tools or answer questions. Do not ask. Continue without this tool call, or do the work another way that needs no approval.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    Allow,
    Deny(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Requested {
    pub name: Option<String>,
    pub mcp: Option<McpToolIdentity>,
}

pub(crate) fn acp_mcp_tool(name: &str, servers: &[String]) -> Option<McpToolIdentity> {
    let mut found: Option<McpToolIdentity> = None;
    for server in servers {
        let prefixes = [
            format!("mcp__{server}__"),
            format!("mcp_{server}_"),
            format!("{server}."),
        ];
        if let Some(tool) = prefixes
            .iter()
            .find_map(|prefix| name.strip_prefix(prefix.as_str()).filter(|s| !s.is_empty()))
        {
            if found.as_ref().is_some_and(|m| &m.server != server) {
                return None;
            }
            found = Some(McpToolIdentity {
                server: server.clone(),
                tool: tool.into(),
            });
        }
    }
    found
}

pub(crate) fn answer(policy: Option<&ToolPolicy>, request: &Requested) -> Option<Answer> {
    let policy = policy?;
    if policy.preapproved.iter().any(|r| refers_to(r, request)) {
        return Some(Answer::Allow);
    }
    refusal(Some(policy))
}

pub(crate) fn refusal(policy: Option<&ToolPolicy>) -> Option<Answer> {
    let policy = policy?;
    if policy.unmatched != Some(UnmatchedPermission::Deny) {
        return None;
    }
    let message = policy
        .deny_message
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(DEFAULT_DENY_MESSAGE);
    Some(Answer::Deny(message.to_string()))
}

pub(crate) fn inherit(own: Option<ToolPolicy>, parent: Option<&ToolPolicy>) -> Option<ToolPolicy> {
    let Some(parent) = parent.filter(|p| p.unmatched == Some(UnmatchedPermission::Deny)) else {
        return own;
    };
    let deny_message = own
        .as_ref()
        .and_then(|o| o.deny_message.clone())
        .or_else(|| parent.deny_message.clone());
    Some(ToolPolicy {
        preapproved: own.map(|o| o.preapproved).unwrap_or_default(),
        unmatched: Some(UnmatchedPermission::Deny),
        deny_message,
    })
}

pub(crate) fn check(policy: &mut ToolPolicy, servers: &[String]) -> Result<(), String> {
    for r in &mut policy.preapproved {
        match r {
            ToolRef::Tool { name } => *name = name.trim().to_owned(),
            ToolRef::Mcp { server, tool } => {
                *server = server.trim().to_owned();
                *tool = tool.trim().to_owned();
            }
        }
        match r {
            ToolRef::Tool { name } if name.trim().is_empty() => {
                return Err("tool_policy: a preapproved tool needs a name".into());
            }
            ToolRef::Mcp { server, tool } if server.trim().is_empty() || tool.trim().is_empty() => {
                return Err("tool_policy: a preapproved MCP tool needs a server and a tool".into());
            }
            ToolRef::Mcp { server, tool } if !servers.contains(server) => {
                return Err(format!(
                    "tool_policy preapproval '{server}.{tool}' requires MCP server '{server}' in the agent's sessions"
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn refers_to(r: &ToolRef, request: &Requested) -> bool {
    match r {
        ToolRef::Tool { name } => request.mcp.is_none() && request.name.as_deref() == Some(name),
        ToolRef::Mcp { server, tool } => request
            .mcp
            .as_ref()
            .is_some_and(|m| &m.server == server && &m.tool == tool),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_identity_requires_one_configured_server() {
        let servers = vec!["a".into(), "a_b".into()];
        for name in ["mcp__a__x", "mcp_a_x", "a.x"] {
            assert_eq!(
                acp_mcp_tool(name, &servers),
                Some(McpToolIdentity {
                    server: "a".into(),
                    tool: "x".into()
                })
            );
        }
        assert_eq!(acp_mcp_tool("mcp_a_b_x", &servers), None);
        assert_eq!(acp_mcp_tool("mcp__unknown__x", &servers), None);
    }

    fn tool(name: &str) -> ToolRef {
        ToolRef::Tool { name: name.into() }
    }

    fn mcp(server: &str, tool: &str) -> ToolRef {
        ToolRef::Mcp {
            server: server.into(),
            tool: tool.into(),
        }
    }

    fn bash() -> Requested {
        Requested {
            name: Some("Bash".into()),
            mcp: None,
        }
    }

    fn echo_ping(server: &str) -> Requested {
        Requested {
            name: Some("mcp__test_mcp__echo_ping".into()),
            mcp: Some(McpToolIdentity {
                server: server.into(),
                tool: "echo_ping".into(),
            }),
        }
    }

    fn policy(preapproved: Vec<ToolRef>, unmatched: Option<UnmatchedPermission>) -> ToolPolicy {
        ToolPolicy {
            preapproved,
            unmatched,
            deny_message: None,
        }
    }

    #[test]
    fn approves_a_preapproved_mcp_or_native_tool() {
        let p = policy(vec![mcp("test_mcp", "echo_ping")], None);
        assert_eq!(
            answer(Some(&p), &echo_ping("test_mcp")),
            Some(Answer::Allow)
        );
        let p = policy(vec![tool("Bash")], None);
        assert_eq!(answer(Some(&p), &bash()), Some(Answer::Allow));
    }

    #[test]
    fn leaves_unlisted_tools_to_a_person_by_default() {
        let p = policy(
            vec![
                mcp("test_mcp", "other_tool"),
                tool("mcp__test_mcp__echo_ping"),
            ],
            None,
        );
        assert_eq!(answer(Some(&p), &bash()), None);
        assert_eq!(answer(Some(&p), &echo_ping("other")), None);
        assert_eq!(answer(Some(&p), &echo_ping("test_mcp")), None);
        let ask = policy(vec![], Some(UnmatchedPermission::Ask));
        assert_eq!(answer(Some(&ask), &bash()), None);
        assert_eq!(answer(None, &bash()), None);
    }

    #[test]
    fn denies_unmatched_requests_with_the_policys_message_or_the_default() {
        let mut p = policy(vec![], Some(UnmatchedPermission::Deny));
        let Some(Answer::Deny(message)) = answer(Some(&p), &bash()) else {
            panic!("expected a refusal");
        };
        assert!(message.contains("no person"), "{message}");
        p.deny_message = Some("Skip it.".into());
        assert_eq!(
            answer(Some(&p), &bash()),
            Some(Answer::Deny("Skip it.".into()))
        );
        p.deny_message = Some("  ".into());
        assert_eq!(
            answer(Some(&p), &bash()),
            Some(Answer::Deny(DEFAULT_DENY_MESSAGE.into()))
        );
    }

    #[test]
    fn a_subagent_inherits_the_refusal_but_not_the_approvals() {
        let root = ToolPolicy {
            preapproved: vec![tool("Bash")],
            unmatched: Some(UnmatchedPermission::Deny),
            deny_message: Some("Skip it.".into()),
        };
        let child = inherit(None, Some(&root)).unwrap();
        let grandchild = inherit(
            Some(policy(vec![], Some(UnmatchedPermission::Ask))),
            Some(&child),
        )
        .unwrap();
        for p in [&child, &grandchild] {
            assert_eq!(
                answer(Some(p), &bash()),
                Some(Answer::Deny("Skip it.".into()))
            );
        }
        let asks = policy(vec![tool("Bash")], None);
        assert_eq!(inherit(None, Some(&asks)), None);
        assert_eq!(answer(inherit(None, Some(&asks)).as_ref(), &bash()), None);
    }

    #[test]
    fn mcp_approvals_need_a_server_the_sessions_get() {
        let servers = vec!["paseo".to_string()];
        assert!(
            check(
                &mut policy(vec![mcp("paseo", "speak"), tool("Bash")], None),
                &servers
            )
            .is_ok()
        );
        let mut padded = policy(vec![mcp(" paseo ", " speak "), tool(" Bash ")], None);
        check(&mut padded, &servers).unwrap();
        assert_eq!(padded.preapproved, [mcp("paseo", "speak"), tool("Bash")]);
        let err = check(&mut policy(vec![mcp("hub", "reply")], None), &servers).unwrap_err();
        assert!(err.contains("requires MCP server 'hub'"), "{err}");
        assert!(check(&mut policy(vec![tool(" ")], None), &servers).is_err());
    }
}
