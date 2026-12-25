//! Steering agy, which takes a `session/prompt` sent during a turn into that turn
//! (`runtime/prompt_lane.rs`). TS: `packages/plugin/src/server/acp.test.ts`,
//! "deferTurnOnRunningTools with steerPendingPrompt".

use super::*;

/// An Antigravity turn whose fake agy answers only what the test tells it to.
struct Turn {
    e: Env,
    id: String,
}

impl Turn {
    /// A turn running on the prompt "initial", which agy has received.
    async fn open() -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("repo"))?;
        let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[agents]\nprobe = false\n[agents.providers.antigravity]\ncommand = {bin:?}\nargs = [\"acp\"]\nenv = {{ FAKE_ACP_LOG = {:?}, FAKE_ACP_SCRIPT = {:?} }}\n",
                dir.path().join("acp.log"),
                dir.path().join("script"),
            ),
        )?;
        let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
        let e = Env { dir, ctx };
        let agent = e
            .call(
                "agent.create",
                json!({"workspace_id": WS, "provider": "antigravity", "prompt": "initial"}),
            )
            .await?;
        let id = agent["id"].as_str().unwrap_or_default().to_string();
        let t = Self { e, id };
        t.received(&["initial"]).await?;
        Ok(t)
    }

    /// The prompts agy received, by their last text block (the daemon's own come first).
    fn prompts(&self) -> Vec<String> {
        self.e
            .log()
            .iter()
            .filter(|m| m["method"] == "session/prompt")
            .filter_map(|m| m["params"]["prompt"].as_array()?.last()?["text"].as_str())
            .map(str::to_string)
            .collect()
    }

    async fn received(&self, prompts: &[&str]) -> anyhow::Result<()> {
        until("agy has the prompts", || self.prompts() == prompts).await
    }

    fn step(&self, step: Value) -> anyhow::Result<()> {
        use std::io::Write;
        let path = self.e.dir.path().join("script");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(f.write_all(format!("{step}\n").as_bytes())?)
    }

    fn respond(&self, prompt: usize, reason: &str) -> anyhow::Result<()> {
        self.step(json!({"reply": prompt, "reason": reason}))
    }

    fn tool(&self, id: &str, status: &str) -> anyhow::Result<()> {
        let update = if status == "in_progress" {
            json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": id, "status": status})
        } else {
            json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status})
        };
        self.step(json!({ "update": update }))
    }

    fn say(&self, text: &str) -> anyhow::Result<()> {
        self.step(json!({"update": {"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text}}}))
    }

    /// agy's sign that a reply is complete.
    fn usage(&self) -> anyhow::Result<()> {
        self.step(json!({"update": {"sessionUpdate": "usage_update", "used": 150, "size": 1000}}))
    }

    async fn steer(&self, text: &str) -> anyhow::Result<()> {
        let r = self
            .e
            .call("agent.steer", json!({"id": self.id, "text": text}))
            .await?;
        anyhow::ensure!(r == json!({"steered": true}), "{text}: {r}");
        Ok(())
    }

    /// Wait until the timeline shows `text` in a reply.
    async fn shows(&self, text: &str) -> anyhow::Result<()> {
        for _ in 0..400 {
            if self.replies().await?.iter().any(|r| r.contains(text)) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::bail!("no reply {text:?}: {:?}", self.replies().await?)
    }

    async fn replies(&self) -> anyhow::Result<Vec<String>> {
        let items = self.e.items(&self.id).await?;
        Ok(of_kind(&items, TimelineKind::AssistantMessage)
            .iter()
            .filter_map(|i| i.data["text"].as_str().map(str::to_string))
            .collect())
    }

    async fn notices(&self) -> anyhow::Result<Vec<String>> {
        let items = self.e.items(&self.id).await?;
        Ok(of_kind(&items, TimelineKind::System)
            .iter()
            .filter_map(|i| i.data["text"].as_str().map(str::to_string))
            .collect())
    }

    /// The turn goes on: it did not end while the daemon handled everything sent so far.
    async fn still_running(&self) -> anyhow::Result<()> {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let items = self.e.items(&self.id).await?;
        anyhow::ensure!(
            of_kind(&items, TimelineKind::TurnEnd).is_empty(),
            "the turn ended: {items:?}"
        );
        Ok(())
    }

    /// Wait for the end of the turn: the only one, for `reason`.
    async fn ends(&self, reason: &str) -> anyhow::Result<()> {
        let agent = self.e.wait(&self.id).await?;
        anyhow::ensure!(agent.status == AgentStatus::Idle, "{:?}", agent.status);
        let items = self.e.items(&self.id).await?;
        let ends: Vec<_> = of_kind(&items, TimelineKind::TurnEnd)
            .iter()
            .map(|i| i.data["reason"].clone())
            .collect();
        anyhow::ensure!(ends == [json!(reason)], "{ends:?}");
        Ok(())
    }

    fn cancels(&self) -> usize {
        let log = self.e.log();
        log.iter()
            .filter(|m| m["method"] == "session/cancel")
            .count()
    }
}

const UNSENT: &str = "Follow-up prompt failed: The turn ended before this follow-up was sent.";
const REJECTED: &str = "Follow-up prompt failed: model overloaded";

/// TS: "keeps both workers running across an acknowledged steer and two more follow-ups".
#[tokio::test]
async fn steers_join_the_turn_two_prompts_at_a_time() -> anyhow::Result<()> {
    let t = Turn::open().await?;
    t.tool("red", "in_progress")?;
    t.tool("blue", "in_progress")?;
    t.steer("A").await?;
    t.received(&["initial", "A"]).await?;
    t.respond(0, "end_turn")?;
    t.say("Acknowledged A")?;
    t.usage()?;
    t.shows("Acknowledged A").await?;
    t.steer("B").await?;
    t.steer("C").await?;
    t.received(&["initial", "A", "B"]).await?;
    t.still_running().await?;
    assert_eq!(t.prompts().len(), 3, "C waits for A's answer");
    t.respond(1, "end_turn")?;
    t.received(&["initial", "A", "B", "C"]).await?;
    t.respond(2, "end_turn")?;
    t.tool("blue", "completed")?;
    t.tool("red", "completed")?;
    t.say("Both workers finished.")?;
    t.usage()?;
    t.respond(3, "end_turn")?;
    t.ends("end_turn").await?;

    assert_eq!(t.cancels(), 0);
    assert_eq!(
        t.replies().await?,
        ["Acknowledged A", "Both workers finished."]
    );
    let items = t.e.items(&t.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .iter()
        .map(|i| (i.data["text"].clone(), i.data["steered"] == true))
        .collect();
    assert_eq!(
        users,
        [
            (json!("initial"), false),
            (json!("A"), true),
            (json!("B"), true),
            (json!("C"), true)
        ]
    );
    for tool in of_kind(&items, TimelineKind::ToolCall) {
        assert_eq!(tool.data["status"], "completed");
    }
    let agent = t.e.wait(&t.id).await?;
    assert!(agent.capabilities.contains(&"steer".to_string()));
    Ok(())
}

/// TS: "finishes immediately after the last reply when no tool is open" and "keeps the running
/// tool on a single steer even if that steer answers first".
#[tokio::test]
async fn the_last_answer_ends_a_turn_with_no_open_tool() -> anyhow::Result<()> {
    for steer_first in [false, true] {
        let t = Turn::open().await?;
        t.tool("cmd", "in_progress")?;
        t.steer("A").await?;
        t.received(&["initial", "A"]).await?;
        t.respond(usize::from(steer_first), "end_turn")?;
        t.still_running().await?;
        t.tool("cmd", "completed")?;
        let started = std::time::Instant::now();
        t.respond(usize::from(!steer_first), "end_turn")?;
        t.ends("end_turn").await?;
        assert!(started.elapsed() < Duration::from_millis(1500));
    }
    Ok(())
}

/// TS: "waits for the background reply when a later steer overlaps tool completion" and
/// "separates an unlabelled background reply sent immediately after a steer response".
#[tokio::test]
async fn a_background_reply_after_a_steer_is_waited_for_and_kept_apart() -> anyhow::Result<()> {
    let t = Turn::open().await?;
    t.tool("worker", "in_progress")?;
    t.steer("A").await?;
    t.received(&["initial", "A"]).await?;
    t.respond(0, "end_turn")?;
    t.respond(1, "end_turn")?;
    t.still_running().await?;
    t.steer("B").await?;
    t.received(&["initial", "A", "B"]).await?;
    t.tool("worker", "completed")?;
    t.say("Steer reply")?;
    t.usage()?;
    t.respond(2, "end_turn")?;
    t.say("Background ")?;
    t.still_running().await?;
    t.say("result")?;
    t.usage()?;
    t.ends("end_turn").await?;
    assert_eq!(t.replies().await?, ["Steer reply", "Background result"]);
    Ok(())
}

/// TS: "drains Stop without sending queued steers".
#[tokio::test]
async fn stop_reports_the_steers_it_did_not_send() -> anyhow::Result<()> {
    for handoff in [false, true] {
        let t = Turn::open().await?;
        for text in ["A", "B", "C"] {
            t.steer(text).await?;
        }
        t.received(&["initial", "A"]).await?;
        let mut sent = vec!["initial", "A"];
        if handoff {
            t.respond(0, "end_turn")?;
            sent.push("B");
            t.received(&sent).await?;
        }
        t.e.call("agent.cancel", json!({"id": t.id})).await?;
        until("agy was told", || t.cancels() == 1).await?;
        t.respond(if handoff { 2 } else { 0 }, "cancelled")?;
        t.respond(1, "cancelled")?;
        t.ends("cancelled").await?;
        assert_eq!(t.prompts(), sent);
        assert_eq!(
            t.notices().await?,
            vec![UNSENT; if handoff { 1 } else { 2 }]
        );
    }
    Ok(())
}

/// TS: "initial $initial, steer $steer" (without its refusals, which TS's transformer fails).
#[tokio::test]
async fn both_answers_decide_how_the_turn_ends() -> anyhow::Result<()> {
    let case = |initial: &'static str, steer: &'static str, first: usize| async move {
        let t = Turn::open().await?;
        t.steer("A").await?;
        t.steer("B").await?;
        t.received(&["initial", "A"]).await?;
        let reasons = [initial, steer];
        t.respond(first, reasons[first])?;
        // B goes out in the place of the answered prompt, unless that answer ends the turn: a
        // token limit does for the turn's own prompt, not for a steer.
        let ending = reasons[first] == "cancelled" || (first == 0 && initial == "max_tokens");
        if !ending {
            t.received(&["initial", "A", "B"]).await?;
        }
        t.respond(1 - first, reasons[1 - first])?;
        if !ending {
            t.respond(2, "end_turn")?;
        }
        t.ends(if reasons.contains(&"cancelled") {
            "cancelled"
        } else {
            initial
        })
        .await?;
        assert_eq!(t.prompts().len(), if ending { 2 } else { 3 });
        let expected: &[&str] = if ending { &[UNSENT] } else { &[] };
        assert_eq!(t.notices().await?, expected);
        anyhow::Ok(())
    };
    let mut cases = vec![];
    for initial in ["end_turn", "max_tokens"] {
        for steer in ["end_turn", "max_tokens", "cancelled"] {
            for first in [0, 1] {
                cases.push(case(initial, steer, first));
            }
        }
    }
    futures::future::try_join_all(cases).await?;
    Ok(())
}

/// TS: "ignores a superseded token limit" and "keeps a token limit if the newer steer is
/// rejected".
#[tokio::test]
async fn the_newest_answered_steer_decides_on_a_token_limit() -> anyhow::Result<()> {
    for first in [1, 2] {
        for rejected in [false, true] {
            let t = Turn::open().await?;
            t.steer("A").await?;
            t.received(&["initial", "A"]).await?;
            t.respond(0, "end_turn")?;
            t.steer("B").await?;
            t.received(&["initial", "A", "B"]).await?;
            for prompt in [first, 3 - first] {
                match prompt {
                    1 => t.respond(1, "max_tokens")?,
                    _ if rejected => t.step(json!({"reject": 2}))?,
                    _ => t.respond(2, "end_turn")?,
                }
            }
            t.ends(if rejected { "max_tokens" } else { "end_turn" })
                .await?;
            let expected: &[&str] = if rejected { &[REJECTED] } else { &[] };
            assert_eq!(t.notices().await?, expected);
        }
    }
    Ok(())
}

/// TS: "releases the right steer after a RPC error".
#[tokio::test]
async fn a_rejected_steer_lets_the_next_one_go() -> anyhow::Result<()> {
    let t = Turn::open().await?;
    for text in ["A", "B", "C"] {
        t.steer(text).await?;
    }
    t.received(&["initial", "A"]).await?;
    t.respond(0, "end_turn")?;
    t.received(&["initial", "A", "B"]).await?;
    t.step(json!({"reject": 2}))?;
    t.received(&["initial", "A", "B", "C"]).await?;
    t.respond(3, "end_turn")?;
    t.respond(1, "end_turn")?;
    t.ends("end_turn").await?;
    assert_eq!(t.notices().await?, [REJECTED]);
    Ok(())
}

/// TS: "reports an unsent steer after error and drains the sent one", "retains a transformer
/// failure from the steer when the original finishes normally" and "reports accepted unsent
/// steers ... on unexpected transport close".
#[tokio::test]
async fn a_failed_prompt_fails_the_turn_and_reports_unsent_steers() -> anyhow::Result<()> {
    for how in ["reject", "error reply", "exit"] {
        let t = Turn::open().await?;
        t.steer("A").await?;
        t.received(&["initial", "A"]).await?;
        t.steer("B").await?;
        let error = match how {
            "reject" => {
                t.step(json!({"reject": 0}))?;
                t.respond(1, "end_turn")?;
                "model overloaded"
            }
            "error reply" => {
                t.say("Checking.\n⚠ RESOURCE_EXHAUSTED (code 429): Quota exceeded.\n")?;
                t.respond(1, "end_turn")?;
                t.respond(0, "end_turn")?;
                "Quota exceeded"
            }
            _ => {
                t.step(json!({"exit": true}))?;
                "exited"
            }
        };
        let agent = t.e.wait(&t.id).await?;
        assert_eq!(agent.status, AgentStatus::Error, "{how}");
        let items = t.e.items(&t.id).await?;
        let errors = of_kind(&items, TimelineKind::Error);
        assert_eq!(errors.len(), 1, "{how}: {errors:?}");
        let message = errors[0].data["message"].as_str().unwrap_or_default();
        assert!(message.contains(error), "{how}: {message}");
        assert_eq!(t.prompts().len(), 2, "{how}");
        assert_eq!(t.notices().await?, [UNSENT], "{how}");
    }
    Ok(())
}

/// With no turn left to join, a steer is the next prompt.
#[tokio::test]
async fn a_steer_after_the_turn_is_a_prompt() -> anyhow::Result<()> {
    let t = Turn::open().await?;
    t.respond(0, "end_turn")?;
    t.ends("end_turn").await?;
    let r =
        t.e.call("agent.steer", json!({"id": t.id, "text": "later"}))
            .await?;
    assert_eq!(r["steered"], false);
    t.received(&["initial", "later"]).await?;
    t.respond(1, "end_turn")?;
    assert_eq!(t.e.wait(&t.id).await?.status, AgentStatus::Idle);
    Ok(())
}
