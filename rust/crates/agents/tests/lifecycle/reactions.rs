//! Reactions to replies.

use super::*;

#[tokio::test]
async fn reaction_without_text_only_stores_the_chip() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hello")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let reply = &of_kind(&items, TimelineKind::AssistantMessage)[0].id;
    let anchor = json!({"quote": "part0", "occurrence": 0});
    let r = e
        .call(
            "agent.reaction.add",
            json!({
                "id": a.id, "item": reply, "emoji":"🤔", "anchor":anchor
            }),
        )
        .await?;
    assert!(r.get("prompt").is_none());
    assert_eq!(r["item"]["data"]["reactions"][0]["anchor"], anchor);
    let items = e.items(&a.id).await?;
    assert_eq!(of_kind(&items, TimelineKind::UserMessage).len(), 1);
    Ok(())
}

/// `agent.reaction.add` stores the emoji on the reply it answers, so every
/// device sees the chip and a reload keeps it, and sends the quote reply as a
/// prompt: sent at once when the agent is idle, queued behind a running turn
/// (never steered in).
#[tokio::test]
async fn reactions_are_stored_on_the_reply_and_send_the_quote() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hello")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let reply = of_kind(&items, TimelineKind::AssistantMessage)[0]
        .id
        .clone();
    let mut sub = e
        .ctx
        .subscribe_local(phone(), "agent.timeline", json!({"id": a.id}), None)
        .await?;

    let r = e
        .call(
            "agent.reaction.add",
            json!({"id": a.id, "item": reply, "emoji": "👍", "text": "> part0\n\n👍"}),
        )
        .await?;
    assert_eq!(r["prompt"]["queued"], false);
    assert_eq!(r["item"]["data"]["reactions"][0]["emoji"], "👍");
    assert_eq!(r["item"]["data"]["reactions"][0]["by"], "phone");
    // The chip reaches subscribers as an upsert of the same item.
    let delta = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = sub.events.next().await {
            if let SubEvent::Delta { delta, .. } = ev
                && delta["item"]["data"]["reactions"][0]["emoji"] == "👍"
            {
                return Some(delta);
            }
        }
        None
    })
    .await?;
    assert!(delta.is_some());
    e.wait(&a.id).await?;

    // A second emoji adds a chip; the same emoji again does not.
    e.call(
        "agent.reaction.add",
        json!({"id": a.id, "item": reply, "emoji": "❓", "text": "> part0\n\n❓"}),
    )
    .await?;
    e.wait(&a.id).await?;
    e.call(
        "agent.reaction.add",
        json!({"id": a.id, "item": reply, "emoji": "👍", "text": "> part0\n\n👍"}),
    )
    .await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let emojis: Vec<_> = of_kind(&items, TimelineKind::AssistantMessage)[0].data["reactions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| r["emoji"].clone())
        .collect();
    assert_eq!(emojis, vec![json!("👍"), json!("❓")]);
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .iter()
        .map(|i| i.data["text"].clone())
        .collect();
    assert_eq!(users.len(), 4);
    assert_eq!(users[1], "> part0\n\n👍");

    // Only a finished reply takes a reaction.
    let user = of_kind(&items, TimelineKind::UserMessage)[0].id.clone();
    let err = e
        .call(
            "agent.reaction.add",
            json!({"id": a.id, "item": user, "emoji": "👍", "text": "x"}),
        )
        .await;
    assert_eq!(err.err().map(|e| e.code), Some("bad_request".into()));
    let err = e
        .call(
            "agent.reaction.add",
            json!({"id": a.id, "item": "itm_nope", "emoji": "👍", "text": "x"}),
        )
        .await;
    assert_eq!(err.err().map(|e| e.code), Some("not_found".into()));
    Ok(())
}

/// A reaction on a quoted span is a chip of its own: the same emoji on another
/// span or occurrence adds one, the same emoji on the same span does not, and
/// the anchor is stored with the chip.
#[tokio::test]
async fn anchored_reactions_keep_their_quote() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hello")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let reply = of_kind(&items, TimelineKind::AssistantMessage)[0]
        .id
        .clone();
    let react = |emoji: &str, quote: &str, occurrence: u32| {
        json!({
            "id": a.id, "item": reply, "emoji": emoji, "text": format!("> {quote}\n\n{emoji}"),
            "anchor": {"quote": quote, "occurrence": occurrence},
        })
    };
    e.call("agent.reaction.add", react("👎", "part0", 0))
        .await?;
    e.wait(&a.id).await?;
    e.call("agent.reaction.add", react("👎", "part0", 1))
        .await?;
    e.wait(&a.id).await?;
    e.call("agent.reaction.add", react("👎", "part0", 0))
        .await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let chips = of_kind(&items, TimelineKind::AssistantMessage)[0].data["reactions"].clone();
    assert_eq!(
        chips,
        json!([
            {"emoji": "👎", "by": "phone", "at": chips[0]["at"], "anchor": {"quote": "part0", "occurrence": 0}},
            {"emoji": "👎", "by": "phone", "at": chips[1]["at"], "anchor": {"quote": "part0", "occurrence": 1}},
        ])
    );

    let err = e.call("agent.reaction.add", react("👎", "   ", 0)).await;
    assert_eq!(err.err().map(|e| e.code), Some("bad_request".into()));
    Ok(())
}

#[tokio::test]
async fn a_reaction_during_a_turn_is_queued_not_steered() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hello")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let reply = of_kind(&items, TimelineKind::AssistantMessage)[0]
        .id
        .clone();
    e.call("agent.prompt", json!({"id": a.id, "text": "slow please"}))
        .await?;
    let r = e
        .call(
            "agent.reaction.add",
            json!({"id": a.id, "item": reply, "emoji": "🤔", "text": "> part0\n\n🤔"}),
        )
        .await?;
    assert_eq!(r["prompt"]["queued"], true);
    assert_eq!(r["item"]["data"]["reactions"][0]["emoji"], "🤔");
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    assert!(
        of_kind(&items, TimelineKind::UserMessage)
            .iter()
            .any(|i| i.data["text"] == "> part0\n\n🤔" && i.data["steered"].is_null())
    );
    Ok(())
}
