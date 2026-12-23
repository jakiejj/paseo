//! Tool policies on unattended agents.

use super::*;

/// Creates an agent with `tool_policy` (and `parent`) that runs `prompt`.
async fn create_with_policy(
    e: &Env,
    prompt: &str,
    tool_policy: Value,
    parent: Option<&str>,
) -> ApiResult<Agent> {
    let mut p = json!({"workspace_id": WS, "provider": "fake", "prompt": prompt, "tool_policy": tool_policy});
    if let Some(parent) = parent {
        p["parent"] = json!(parent);
    }
    Ok(serde_json::from_value(e.call("agent.create", p).await?).unwrap())
}

/// The fake's replies to `session/request_permission` and `elicitation/create` requests.
fn permission_replies(e: &Env) -> Vec<Value> {
    e.log()
        .into_iter()
        .filter(|m| m.get("method").is_none() && m["result"].is_object())
        .map(|m| m["result"].clone())
        .filter(|r| r.get("outcome").is_some() || r.get("action").is_some())
        .collect()
}

/// TS "approves a preapproved %s without showing a prompt": the tool policy answers a request
/// it lists before anyone is asked; no permission item shows and the agent never blocks.
#[tokio::test]
async fn tool_policy_approves_a_preapproved_tool_unasked() -> anyhow::Result<()> {
    let e = env().await?;
    let a = create_with_policy(
        &e,
        "speak permission",
        json!({"preapproved": [{"kind": "mcp", "server":"paseo","tool":"speak"}]}),
        None,
    )
    .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert!(of_kind(&items, TimelineKind::Permission).is_empty());
    assert_eq!(
        of_kind(&items, TimelineKind::AssistantMessage)[0].data["text"],
        "edited"
    );
    assert_eq!(
        permission_replies(&e),
        vec![json!({"outcome": {"outcome": "selected", "optionId": "allow"}})]
    );
    Ok(())
}

/// TS "leaves %s to a person by default": a request the policy does not list still asks.
#[tokio::test]
async fn tool_policy_leaves_unlisted_tools_to_a_person_by_default() -> anyhow::Result<()> {
    let e = env().await?;
    let a = create_with_policy(
        &e,
        "speak permission",
        json!({"preapproved": [{"kind": "tool", "name": "mcp__paseo__speak"}]}),
        None,
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let pending = e.call("agent.permissions", json!({"id": a.id})).await?;
    assert_eq!(pending.as_array().map(Vec::len), Some(1));
    Ok(())
}

/// TS "denies %s the policy does not cover when unmatched is deny" and "denies with %s": the
/// refusal picks the reject option and carries the message; a question is declined.
#[tokio::test]
async fn tool_policy_denies_unmatched_requests_and_questions() -> anyhow::Result<()> {
    let e = env().await?;
    let a = create_with_policy(
        &e,
        "permission",
        json!({"preapproved": [], "unmatched": "deny", "deny_message": "Skip it."}),
        None,
    )
    .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert!(of_kind(&items, TimelineKind::Permission).is_empty());
    assert_eq!(
        of_kind(&items, TimelineKind::AssistantMessage)[0].data["text"],
        "skipped"
    );
    assert_eq!(
        permission_replies(&e),
        vec![
            json!({"outcome": {"outcome": "selected", "optionId": "reject"},
                    "_meta": {"paseo": {"denyMessage": "Skip it."}}})
        ]
    );

    e.call("agent.prompt", json!({"id": a.id, "text": "question"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert!(of_kind(&items, TimelineKind::Permission).is_empty());
    let answer = &permission_replies(&e)[1];
    assert_eq!(answer["action"], "decline");
    assert_eq!(answer["_meta"]["paseo"]["denyMessage"], "Skip it.");
    Ok(())
}

/// TS "a subagent of an agent that denies unmatched requests denies them too" and "a subagent
/// of an agent without a refusal still asks a person".
#[tokio::test]
async fn tool_policy_refusal_carries_over_to_subagents() -> anyhow::Result<()> {
    let e = env().await?;
    let root = create_with_policy(
        &e,
        "hello",
        json!({"preapproved": [{"kind": "tool", "name": "mcp__paseo__speak"}], "unmatched": "deny", "deny_message": "Skip it."}),
        None,
    )
    .await?;
    e.wait(&root.id).await?;
    let child = create_with_policy(&e, "hello", Value::Null, Some(&root.id)).await?;
    e.wait(&child.id).await?;
    let grandchild = create_with_policy(
        &e,
        "speak permission",
        json!({"preapproved": [], "unmatched": "ask"}),
        Some(&child.id),
    )
    .await?;
    // Only the refusal is inherited; the parent's approvals are its own.
    assert_eq!(e.wait(&grandchild.id).await?.status, AgentStatus::Idle);
    let replies = permission_replies(&e);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["outcome"]["optionId"], "reject");
    assert_eq!(replies[0]["_meta"]["paseo"]["denyMessage"], "Skip it.");

    let asks = create_with_policy(
        &e,
        "hello",
        json!({"preapproved": [{"kind": "tool", "name": "mcp__paseo__speak"}]}),
        None,
    )
    .await?;
    e.wait(&asks.id).await?;
    let child = create_with_policy(&e, "speak permission", Value::Null, Some(&asks.id)).await?;
    assert_eq!(e.wait(&child.id).await?.status, AgentStatus::Blocked);
    Ok(())
}

#[tokio::test]
async fn tool_policy_survives_a_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db = dir.path().join("paseo.db");
    let ctx = boot(dir.path(), Db::open(&db)?).await?;
    let e = Env { dir, ctx };
    let a = create_with_policy(
        &e,
        "hello",
        json!({"preapproved":[], "unmatched":"deny"}),
        None,
    )
    .await?;
    e.wait(&a.id).await?;
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    let Env { dir, ctx } = e;
    drop(ctx);
    let ctx = boot(dir.path(), Db::open(&db)?).await?;
    let e = Env { dir, ctx };
    e.call("agent.prompt", json!({"id":a.id,"text":"permission"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert_eq!(permission_replies(&e)[0]["outcome"]["optionId"], "reject");
    Ok(())
}

/// TS `validateToolPolicyServers`: an MCP approval names a server the agent's sessions get.
#[tokio::test]
async fn tool_policy_mcp_approvals_need_a_known_server() -> anyhow::Result<()> {
    let e = env().await?;
    let err = create_with_policy(
        &e,
        "hello",
        json!({"preapproved": [{"kind": "mcp", "server": "hub", "tool": "reply"}]}),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("requires MCP server 'hub'"), "{err:?}");
    let ok = create_with_policy(
        &e,
        "hello",
        json!({"preapproved": [{"kind": "mcp", "server": "paseo", "tool": "speak"}]}),
        None,
    )
    .await?;
    e.wait(&ok.id).await?;
    Ok(())
}
