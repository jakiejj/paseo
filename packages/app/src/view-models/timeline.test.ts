import { describe, expect, it } from "vitest";
import type { WireTimelineItem } from "@/subscriptions/wire";
import {
  openTurnStartedAt,
  RUST_TIMELINE_EPOCH,
  toolCallDetail,
  toStreamItems,
  toTimelineRows,
} from "./timeline";
import { agentTimelineTopic, EMPTY_TIMELINE } from "@/subscriptions/timeline";
import { createStreamPresentation } from "@/agent-stream/presentation";
import { answeredQuestionText } from "@/tool-calls/presentation";
import { createThreadAttribution } from "@/agent-stream/user-attribution";
import type { UserMessageItem } from "@/types/stream";
import askUserQuestionFrames from "./fixtures/ask-user-question-live.json";

function item(
  index: number,
  kind: string,
  data: Record<string, unknown>,
  patch: Partial<WireTimelineItem> = {},
): WireTimelineItem {
  return {
    id: `it_${index}`,
    agent_id: "a1",
    index,
    kind,
    data,
    done: true,
    created_at: 1_000 + index * 1_000,
    rev: 10 + index,
    ...patch,
  };
}

function toolData(wire: WireTimelineItem): Record<string, unknown> {
  const [row] = toStreamItems(wire, "claude");
  if (row?.kind !== "tool_call") throw new Error("expected a tool call row");
  return row.payload.data as unknown as Record<string, unknown>;
}

describe("timeline view model", () => {
  it("shows the images a user message's host saved, and none for an item that counts them", () => {
    const saved = {
      id: "upload_1",
      fileName: "image.png",
      mimeType: "image/png",
      size: 8,
      path: "/home/me/.paseo-rs/uploads/upload_1/image.png",
    };
    const [user] = toStreamItems(
      item(0, "user_message", { text: "", images: 1, uploaded_images: [saved, { size: 3 }] }),
      "claude",
    );
    expect(user).toMatchObject({
      kind: "user_message",
      images: [{ ...saved, storageType: "daemon-upload" }],
    });

    const [counted] = toStreamItems(item(1, "user_message", { text: "old", images: 1 }), "claude");
    expect(counted).not.toHaveProperty("images");
  });

  it("gives user and assistant rows the wire id as message id, and the item's rev", () => {
    const [user] = toStreamItems(item(0, "user_message", { text: "hi" }), "claude");
    const [assistant] = toStreamItems(item(1, "assistant_message", { text: "hello" }), "claude");

    expect(user).toMatchObject({
      kind: "user_message",
      id: "it_0",
      messageId: "it_0",
      rev: 10,
      text: "hi",
      timelineCursor: { epoch: RUST_TIMELINE_EPOCH, seq: 0 },
    });
    expect(user).not.toHaveProperty("steered");
    expect(assistant).toMatchObject({
      kind: "assistant_message",
      id: "it_1",
      messageId: "it_1",
      rev: 11,
    });
  });

  it("carries the reply's reactions in the order they came, with the span each one answers", () => {
    const [plain] = toStreamItems(item(1, "assistant_message", { text: "hello" }), "claude");
    const [reacted] = toStreamItems(
      item(1, "assistant_message", {
        text: "hello",
        reactions: [
          { emoji: "👍", by: "phone", at: 1 },
          {
            emoji: "❓",
            by: "laptop",
            at: 2,
            anchor: { quote: "the cache", occurrence: 1 },
          },
          { by: "x" },
        ],
      }),
      "claude",
    );

    expect(plain).not.toHaveProperty("reactions");
    expect(reacted).toMatchObject({
      reactions: [{ emoji: "👍" }, { emoji: "❓", anchor: { quote: "the cache", occurrence: 1 } }],
    });
  });

  it("keeps when each reaction was made, and who made it when that was not this client", () => {
    const wire = item(1, "assistant_message", {
      text: "hello",
      reactions: [
        { emoji: "👍", by: "phone", at: 5_000 },
        { emoji: "❓", by: "laptop", at: 6_000 },
      ],
    });
    const [mine] = toStreamItems(wire, "claude", { callerName: "phone" });
    expect(mine).toMatchObject({
      reactions: [
        { emoji: "👍", at: new Date(5_000) },
        { emoji: "❓", by: "laptop", at: new Date(6_000) },
      ],
    });
    if (mine?.kind !== "assistant_message") throw new Error("expected a reply");
    expect(mine.reactions?.[0]).not.toHaveProperty("by");
    // Before the daemon names this client, every reaction counts as yours.
    const [unknown] = toStreamItems(wire, "claude");
    if (unknown?.kind !== "assistant_message") throw new Error("expected a reply");
    expect(unknown.reactions?.map((reaction) => reaction.by)).toEqual([undefined, undefined]);
  });

  it("keeps the Codex steer link on both timeline rows", () => {
    expect(
      toStreamItems(
        item(0, "user_message", { text: "where?", steered: true, steer_id: "s1" }),
        "codex",
      )[0],
    ).toMatchObject({ steerId: "s1" });
    expect(
      toStreamItems(
        item(1, "assistant_message", { text: "here", answer_to_steers: ["s1", null] }),
        "codex",
      )[0],
    ).toMatchObject({ answerToSteers: ["s1"] });
  });

  it("marks a steered user message", () => {
    const [user] = toStreamItems(
      item(0, "user_message", { text: "also this", steered: true }),
      "claude",
    );

    expect(user).toMatchObject({ kind: "user_message", steered: true });
  });

  it("shows seeded_from as a notice naming the source", () => {
    const [full] = toStreamItems(
      item(0, "seeded_from", { agent: "h1/ag_1", rev: 42, mode: "full" }),
      "claude",
    );
    const [summary] = toStreamItems(
      item(0, "seeded_from", { agent: "h1/ag_1", rev: 42, mode: "summary" }),
      "claude",
    );

    // The row shows the source's title (rust-v2/seeded-from.tsx); the text names the bare id.
    expect(full).toMatchObject({
      kind: "notification",
      id: "it_0",
      level: "info",
      message: "Started from ag_1's conversation at revision 42",
      seededFrom: { agent: "h1/ag_1", rev: 42, mode: "full" },
    });
    expect(summary).toMatchObject({
      message: "Started from a summary of ag_1's conversation at revision 42",
      seededFrom: { agent: "h1/ag_1", rev: 42, mode: "summary" },
    });
    const [noRev] = toStreamItems(item(0, "seeded_from", { agent: "h1/ag_1" }), "claude");
    expect(noRev).toMatchObject({
      message: "Started from ag_1's conversation",
      seededFrom: { agent: "h1/ag_1", mode: "full" },
    });
  });

  it("shows a provider switch marker as the provider switch row", () => {
    const [row] = toStreamItems(
      item(3, "system", {
        text: "Switched from claude (opus) to codex.",
        provider_switch: {
          from_provider: "claude",
          to_provider: "codex",
          from_model: "opus",
          from_session_id: "s1",
          context: { included_items: 4, truncated: false, char_count: 120 },
        },
      }),
      "codex",
    );
    expect(row).toMatchObject({
      kind: "provider_switch",
      id: "it_3",
      timelineCursor: { epoch: RUST_TIMELINE_EPOCH, seq: 3 },
      fromProvider: "claude",
      toProvider: "codex",
      fromModel: "opus",
      toModel: null,
      fromSessionId: "s1",
      context: { includedItems: 4, truncated: false, charCount: 120, budgetChars: 120 },
    });
    const [plain] = toStreamItems(item(4, "system", { text: "hello" }), "codex");
    expect(plain).toMatchObject({ kind: "notification", message: "hello" });
  });

  it("marks shared session imports without changing prompt text", () => {
    const [shared] = toStreamItems(
      item(0, "user_message", { text: "hi", external: true }),
      "claude",
    );
    expect(shared).toMatchObject({ kind: "user_message", text: "hi", imported: true });
    const [local] = toStreamItems(item(1, "user_message", { text: "hi" }), "claude");
    expect(local).not.toHaveProperty("imported");
  });

  it("attributes a prompt from another agent to that agent, and a thread post to no one", () => {
    const [fromAgent] = toStreamItems(
      item(0, "user_message", { text: "check this", sender: "agent", from_agent: "h2/ag_9" }),
      "claude",
    );
    const [fromThread] = toStreamItems(
      item(1, "user_message", { text: "New post in thread", sender: "thread:t1" }),
      "claude",
    );
    const [fromUser] = toStreamItems(item(2, "user_message", { text: "hi" }), "claude");

    expect(fromAgent).toMatchObject({ sender: { id: "ag_9", serverId: "h2" } });
    expect(fromThread).not.toHaveProperty("sender");
    expect(fromUser).not.toHaveProperty("sender");
  });

  it("shows an agent subscription's notice as the TS daemon's notification tool call", () => {
    const [finished] = toStreamItems(
      item(0, "user_message", {
        text: "Agent agt_2 (Builder) finished.",
        sender: "Builder",
        from_agent: "h1/agt_2",
        from_title: "Builder",
        notice: "finished",
      }),
      "claude",
    );
    const [closed] = toStreamItems(
      item(1, "user_message", { text: "gone", from_agent: "h1/agt_3", notice: "closed" }),
      "claude",
    );

    expect(finished).toMatchObject({
      kind: "tool_call",
      payload: {
        data: {
          name: "agent_finished",
          status: "completed",
          detail: { type: "plain_text", label: "Builder", text: "Agent agt_2 (Builder) finished." },
        },
      },
    });
    expect(closed).toMatchObject({
      kind: "tool_call",
      payload: { data: { name: "agent_closed", detail: { label: "agt_3", text: "gone" } } },
    });
  });

  it("stamps a prompt with the account its origin names", () => {
    const [owner] = toStreamItems(
      item(0, "user_message", { text: "hi", origin: { kind: "device", account_id: "owner" } }),
      "claude",
    );
    const [other] = toStreamItems(
      item(1, "user_message", { text: "yo", origin: { kind: "device", account_id: "acc_2" } }),
      "claude",
    );
    const [older] = toStreamItems(
      item(2, "user_message", { text: "old", origin: { kind: "device" } }),
      "claude",
    );

    expect(owner).toMatchObject({ author: { accountId: "owner", label: "Owner" } });
    expect(other).toMatchObject({ author: { accountId: "acc_2", label: "acc_2" } });
    expect(older).not.toHaveProperty("author");
  });

  it("draws no author line in a thread only the owner wrote in", () => {
    const rows = toTimelineRows(
      [
        item(0, "user_message", { text: "one", origin: { kind: "device", account_id: "owner" } }),
        item(1, "assistant_message", { text: "reply" }),
        item(2, "user_message", { text: "two", origin: { kind: "device", account_id: "owner" } }),
      ],
      "claude",
    );
    const messages = rows.tail.filter((row): row is UserMessageItem => row.kind === "user_message");
    expect(messages.map((message) => message.author?.accountId)).toEqual(["owner", "owner"]);
    // A Paseo RS host lists no accounts yet.
    const attribution = createThreadAttribution().read({ messages, accounts: null, self: null });
    for (const message of messages) {
      expect(attribution.describe(message, null, null)).toEqual({
        author: null,
        startsRun: false,
        endsRun: false,
      });
    }
  });

  it("shows the token name for another client prompt without changing its text", () => {
    const [other] = toStreamItems(
      item(0, "user_message", { text: "leave prompt intact", sender: "Mo's phone" }),
      "claude",
      { callerName: "this browser" },
    );
    const [self] = toStreamItems(
      item(1, "user_message", { text: "mine", sender: "this browser" }),
      "claude",
      { callerName: "this browser" },
    );
    const [automation] = toStreamItems(
      item(2, "user_message", { text: "scheduled", sender: "schedule:nightly" }),
      "claude",
      { callerName: "this browser" },
    );

    expect(other).toMatchObject({ text: "leave prompt intact", callerName: "Mo's phone" });
    expect(self).not.toHaveProperty("callerName");
    expect(automation).not.toHaveProperty("callerName");
  });

  it("shows notices for another client's permission answer and cancellation only", () => {
    const [answered] = toStreamItems(
      item(0, "permission", { answered_by: "Mo's phone" }),
      "claude",
      { callerName: "this browser" },
    );
    const [ownAnswer] = toStreamItems(
      item(1, "permission", { answered_by: "this browser" }),
      "claude",
      { callerName: "this browser" },
    );
    const [cancelled] = toStreamItems(
      item(2, "turn_end", { reason: "cancelled", cancelled_by: "Mo's phone" }),
      "claude",
      { callerName: "this browser" },
    );
    const [ownCancel] = toStreamItems(
      item(3, "turn_end", { reason: "cancelled", cancelled_by: "this browser" }),
      "claude",
      { callerName: "this browser" },
    );
    const [ordinaryEnd] = toStreamItems(
      item(4, "turn_end", { reason: "completed", cancelled_by: "Mo's phone" }),
      "claude",
      { callerName: "this browser" },
    );

    expect(answered).toMatchObject({
      kind: "notification",
      id: "it_0",
      timelineCursor: { seq: 0 },
      message: "Permission answered by Mo's phone",
    });
    expect(ownAnswer).toBeUndefined();
    expect(cancelled).toMatchObject({
      kind: "notification",
      id: "it_2",
      timelineCursor: { seq: 2 },
      message: "Cancelled by Mo's phone",
    });
    expect(ownCancel).toBeUndefined();
    expect(ordinaryEnd).toBeUndefined();
  });

  it("names your own thread posts as yours in a delivery prompt", () => {
    const text =
      'New post in thread "Plan" from qa-browser:\n\nship it\n\nReply with `thread.post` (id `t1`).';
    const delivery = item(0, "user_message", { text, sender: "thread:t1" });

    const [own] = toStreamItems(delivery, "claude", { callerName: "qa-browser" });
    const [other] = toStreamItems(delivery, "claude", { callerName: "someone-else" });
    const [unknown] = toStreamItems(delivery, "claude");
    // A prompt you sent yourself keeps its text, even when it looks like a delivery.
    const [direct] = toStreamItems(
      item(1, "user_message", { text, sender: "qa-browser" }),
      "claude",
      {
        callerName: "qa-browser",
      },
    );

    expect(own).toMatchObject({
      text: 'New post in thread "Plan" from You:\n\nship it\n\nReply with `thread.post` (id `t1`).',
    });
    expect(other).toMatchObject({ text });
    expect(unknown).toMatchObject({ text });
    expect(direct).toMatchObject({ text });
  });

  it("maps rows again when the caller name changes", () => {
    const delivery = item(0, "user_message", {
      text: 'New post in thread "Plan" from me:\n\nhi',
      sender: "thread:t1",
    });
    const before = toTimelineRows([delivery], "claude");
    const after = toTimelineRows([delivery], "claude", { callerName: "me" });

    expect(before.tail[0]).toMatchObject({ text: 'New post in thread "Plan" from me:\n\nhi' });
    expect(after.tail[0]).toMatchObject({ text: 'New post in thread "Plan" from You:\n\nhi' });
  });

  it("maps a thought's done flag to its status", () => {
    const [streaming] = toStreamItems(item(0, "thought", { text: "hm" }, { done: false }), "x");
    const [done] = toStreamItems(item(0, "thought", { text: "hm" }), "x");

    expect(streaming).toMatchObject({ kind: "thought", status: "loading" });
    expect(done).toMatchObject({ kind: "thought", status: "ready" });
  });

  it("maps a tool call with the daemon's detail, under the wire id", () => {
    const [row] = toStreamItems(
      item(0, "tool_call", {
        tool_call_id: "tc_1",
        title: "ls",
        kind: "execute",
        status: "completed",
        detail: { type: "shell", command: "ls", output: "a\nb" },
      }),
      "claude",
    );

    expect(row).toMatchObject({
      kind: "tool_call",
      id: "it_0",
      payload: {
        source: "agent",
        data: { callId: "tc_1", status: "completed", detail: { type: "shell", command: "ls" } },
      },
    });
  });

  it("uses the daemon's detail with camelCase keys, tool_name and a failure message", () => {
    const edit = toolData(
      item(0, "tool_call", {
        tool_call_id: "t1",
        title: "Edit a.ts",
        tool_name: "Edit",
        status: "failed",
        error: "no match",
        kind: "edit",
        detail: { type: "edit", file_path: "a.ts", old_string: "x", new_string: "y" },
      }),
    );
    expect(edit.name).toBe("Edit");
    expect(edit.error).toEqual({ message: "no match" });
    expect(edit.detail).toEqual({ type: "edit", filePath: "a.ts", oldString: "x", newString: "y" });

    const shell = toolData(
      item(0, "tool_call", {
        status: "failed",
        detail: { type: "shell", command: "ls", exit_code: 2 },
      }),
    );
    expect(shell.error).toEqual({ message: "Tool call failed" });
    expect(shell.detail).toEqual({ type: "shell", command: "ls", exitCode: 2 });
  });

  it("names the MCP server and tool the daemon read for a call", () => {
    const echo = toolData(
      item(0, "tool_call", {
        tool_call_id: "t1",
        title: "echo",
        tool_name: "mcp__test_mcp__echo_ping",
        status: "completed",
        mcp: { server: "test_mcp", tool: "echo_ping" },
        detail: { type: "unknown", input: null, output: null },
      }),
    );
    expect(echo.mcp).toEqual({ server: "test_mcp", tool: "echo_ping" });
    const builtin = toolData(
      item(0, "tool_call", { tool_call_id: "t2", tool_name: "Read", mcp: { server: "" } }),
    );
    expect(builtin).not.toHaveProperty("mcp");
  });

  it("passes plan, plain_text and questions through", () => {
    const plan = toolCallDetail(
      item(0, "tool_call", { detail: { type: "plan", text: "1. do it" } }),
    );
    expect(plan).toEqual({ type: "plan", text: "1. do it" });
    const asked = toolData(
      item(0, "tool_call", {
        status: "completed",
        detail: {
          type: "plain_text",
          label: "Question",
          icon: "wrench",
          text: "Which?",
          questions: [{ question: "Which?", options: [{ label: "A" }], multi_select: true }],
        },
      }),
    );
    expect(asked.error).toBeNull();
    expect(asked.detail).toEqual({
      type: "plain_text",
      label: "Question",
      icon: "wrench",
      text: "Which?",
      questions: [{ question: "Which?", options: [{ label: "A" }], multiSelect: true }],
    });
  });

  it("falls back to the ACP fields when there is no detail", () => {
    const read = toolCallDetail(
      item(0, "tool_call", { kind: "read", status: "completed", locations: [{ path: "/r/a.ts" }] }),
    );
    expect(read.type).toBe("read");
  });

  it("maps a plan to a task list", () => {
    const [row] = toStreamItems(
      item(0, "plan", {
        entries: [
          { content: "one", status: "completed" },
          { content: "two", status: "in_progress" },
        ],
      }),
      "claude",
    );

    expect(row).toMatchObject({
      kind: "todo_list",
      id: "it_0",
      items: [
        { text: "one", completed: true },
        { text: "two", completed: false, status: "in_progress" },
      ],
    });
  });

  it("shows system and error items as notices, and hides permission and turn_end", () => {
    expect(toStreamItems(item(0, "system", { text: "compacted" }), "x")).toMatchObject([
      { kind: "notification", level: "info", message: "compacted" },
    ]);
    expect(toStreamItems(item(0, "error", { message: "boom" }), "x")).toMatchObject([
      { kind: "notification", level: "error", message: "boom" },
    ]);
    expect(toStreamItems(item(0, "permission", {}), "x")).toEqual([]);
    expect(toStreamItems(item(0, "turn_end", { reason: "end_turn" }), "x")).toEqual([]);
  });

  it("puts trailing streaming text in the head and keeps row objects across calls", () => {
    const items = [
      item(0, "user_message", { text: "hi" }),
      item(1, "assistant_message", { text: "hel" }, { done: false }),
    ];
    const first = toTimelineRows(items, "claude");
    const second = toTimelineRows(items, "claude");

    expect(first.tail.map((row) => row.id)).toEqual(["it_0"]);
    expect(first.head.map((row) => row.id)).toEqual(["it_1"]);
    expect(second.tail[0]).toBe(first.tail[0]);
    expect(second.head[0]).toBe(first.head[0]);
  });

  it("stretches the row before a turn_end to the turn's end time", () => {
    const rows = toTimelineRows(
      [
        item(0, "user_message", { text: "hi" }),
        item(1, "assistant_message", { text: "hello" }),
        item(2, "turn_end", { reason: "end_turn" }, { created_at: 9_000 }),
      ],
      "claude",
    );

    expect(rows.tail.map((row) => row.id)).toEqual(["it_0", "it_1"]);
    expect(rows.tail[1]?.timestamp.getTime()).toBe(9_000);
    expect(rows.tail[0]?.timestamp.getTime()).toBe(1_000);
  });

  it("dates the open turn from the prompt that opened it, not a steer", () => {
    const opened = [
      item(0, "user_message", { text: "one" }),
      item(1, "assistant_message", { text: "a" }),
      item(2, "turn_end", { reason: "end_turn" }),
      item(3, "user_message", { text: "two" }, { created_at: 7_000 }),
      item(4, "user_message", { text: "also", steered: true }, { created_at: 8_000 }),
      item(5, "assistant_message", { text: "b" }, { done: false }),
    ];

    expect(openTurnStartedAt(opened)).toBe(7_000);
    expect(openTurnStartedAt(opened.slice(0, 3))).toBeUndefined();
    expect(openTurnStartedAt([])).toBeUndefined();
  });
});

describe("an answered question over the live topic", () => {
  // Every `agent.timeline` delta recorded from a Claude agent on a Rust daemon, in order, while it
  // asked one AskUserQuestion and the user submitted "Both": the call appears without its
  // questions, gains them, its permission item opens and closes, the call records the answers
  // while still pending, completes, and the reply streams.
  const frames = askUserQuestionFrames as unknown as { seq: number; delta: unknown }[];

  it("keeps the question and then its answer in the chat at every delta", () => {
    const present = createStreamPresentation();
    let state = EMPTY_TIMELINE;
    let answered = false;
    for (const frame of frames) {
      state = agentTimelineTopic.delta!(state, frame.delta) as typeof state;
      const rows = toTimelineRows(state.items, "claude");
      const shown = present({
        tail: rows.tail,
        head: rows.head,
        transform: undefined,
        display: "collapseTurns",
        expandedTurnHostIds: new Set(),
        isTurnActive: false,
      });
      const question = [...shown.tail, ...shown.head].find(
        (row) => row.kind === "tool_call" && row.id === "itm_0000000000000005",
      );
      if (!state.positions.has("itm_0000000000000005")) continue;
      expect(question, `row at seq ${frame.seq}`).toBeDefined();
      if (question?.kind !== "tool_call" || question.payload.source !== "agent") continue;
      const text = answeredQuestionText(question.payload.data.detail);
      if (text) answered = true;
      else expect(answered, `answer lost at seq ${frame.seq}`).toBe(false);
    }
    expect(answered).toBe(true);
  });
});
