import { describe, expect, it } from "vitest";
import {
  canMergePullRequest,
  cloneFraction,
  checkpointAuthor,
  displayMentions,
  insertMention,
  isOwnPost,
  itemsUpToRev,
  checkpointAuthor,
  displayMentions,
  insertMention,
  isOwnPost,
  itemsUpToRev,
  mentionedMembers,
  mentionQueryAt,
  mentionSuggestions,
  parseAgentRef,
  mentionQueryAt,
  mentionSuggestions,
  parseAgentRef,
  promoteActionFor,
  pullRequestBadge,
  revAtItem,
  rewindPoints,
  sortQueue,
  threadsForWorkspace,
  transcriptSize,
  unreadThreadIds,
} from "./model";
import type { PullRequest, QueuedPrompt, Thread, ThreadMember, TimelineItem } from "./wire";

function item(index: number, kind: string, rev: number | null, text = ""): TimelineItem {
  return {
    id: `item-${index}`,
    agent_id: "agt",
    index,
    kind,
    rev,
    done: true,
    created_at: index,
    data: { text },
  };
}

function pr(overrides: Partial<PullRequest> = {}): PullRequest {
  return {
    number: 7,
    url: "https://github.com/o/r/pull/7",
    title: "Change",
    state: "open",
    draft: false,
    base: "main",
    head: "feature",
    mergeable: "mergeable",
    checks: [],
    checks_state: "success",
    ...overrides,
  };
}

function thread(id: string, overrides: Partial<Thread> = {}): Thread {
  return {
    id,
    title: id,
    workspace: null,
    created_by: "user",
    archived: false,
    created_at: 0,
    members: [],
    last_seq: 0,
    ...overrides,
  };
}

const member = (agent: string, name: string): ThreadMember => ({ agent, name, joined_at: 0 });

describe("queue", () => {
  it("promotes by steering only with the steer capability", () => {
    expect(promoteActionFor(["steer"])).toBe("steer");
    expect(promoteActionFor([])).toBe("send_now");
  });

  it("sorts the queue by position", () => {
    const prompt = (id: string, position: number): QueuedPrompt => ({
      id,
      text: id,
      sender: "user",
      images: 0,
      created_at: 0,
      position,
    });
    expect(sortQueue([prompt("b", 2), prompt("a", 1)]).map((entry) => entry.id)).toEqual(["a", "b"]);
  });
});

describe("threads", () => {
  it("keeps the workspace's and host-wide threads, open and newest first", () => {
    const threads = new Map(
      [
        thread("old", { workspace: "w1", last_seq: 1 }),
        thread("new", { workspace: "w1", last_seq: 5 }),
        thread("host", { last_seq: 3 }),
        thread("other", { workspace: "w2", last_seq: 9 }),
        thread("archived", { workspace: "w1", last_seq: 10, archived: true }),
      ].map((entry) => [entry.id, entry]),
    );
    expect(threadsForWorkspace(threads, "w1").map((entry) => entry.id)).toEqual([
      "new",
      "host",
      "old",
      "archived",
    ]);
    expect(threadsForWorkspace(null, "w1")).toEqual([]);
  });

  it("finds whole-name mentions, longest name first", () => {
    const members = [member("a1", "api"), member("a2", "api tests"), member("a3", "web")];
    expect(mentionedMembers("@API tests please, and @web", members)).toEqual(["a2", "a3"]);
    expect(mentionedMembers("@apiary", members)).toEqual([]);
    expect(mentionedMembers("ping @api.", members)).toEqual(["a1"]);
  });

  it("finds mentions written as agent refs or ids", () => {
    const members = [member("h1/agt_a", "api"), member("h2/agt_b", "web")];
    expect(mentionedMembers("@h2/agt_b and @agt_a, @h9/agt_x", members)).toEqual([
      "h1/agt_a",
      "h2/agt_b",
    ]);
    expect(mentionedMembers("mail@h2/agt_b", members)).toEqual([]);
  });

  it("shows mentioned refs and ids as member names", () => {
    const members = [member("h1/agt_a", "API tests"), member("h2/agt_b", "web")];
    expect(displayMentions("@h1/agt_a, look. cc @agt_b @h9/agt_x", members)).toBe(
      "@API tests, look. cc @web @h9/agt_x",
    );
    expect(displayMentions("mail@h1/agt_a", members)).toBe("mail@h1/agt_a");
  });

  it("reads the @query at the cursor", () => {
    expect(mentionQueryAt("hi @ap", 6)).toEqual({ start: 3, query: "ap" });
    expect(mentionQueryAt("@", 1)).toEqual({ start: 0, query: "" });
    expect(mentionQueryAt("hi @ap now", 10)).toBeNull();
    expect(mentionQueryAt("me@ap", 5)).toBeNull();
    expect(mentionQueryAt("no mention", 10)).toBeNull();
  });

  it("suggests members by title or id, prefix matches first", () => {
    const members = [
      member("h1/agt_a", "Fix the api"),
      member("h1/agt_b", "API tests"),
      member("h2/agt_c", "web"),
    ];
    expect(mentionSuggestions(members, "api").map((m) => m.agent)).toEqual([
      "h1/agt_b",
      "h1/agt_a",
    ]);
    expect(mentionSuggestions(members, "agt_c").map((m) => m.agent)).toEqual(["h2/agt_c"]);
    expect(mentionSuggestions(members, "")).toHaveLength(3);
  });

  it("inserts a mention as the agent ref", () => {
    expect(insertMention("hi @ap there", 3, 6, "h1/agt_a")).toEqual({
      text: "hi @h1/agt_a there",
      cursor: 13,
    });
    expect(insertMention("@", 0, 1, "h1/agt_a")).toEqual({ text: "@h1/agt_a ", cursor: 10 });
  });

  it("finds mentions written as agent refs or ids", () => {
    const members = [member("h1/agt_a", "api"), member("h2/agt_b", "web")];
    expect(mentionedMembers("@h2/agt_b and @agt_a, @h9/agt_x", members)).toEqual([
      "h1/agt_a",
      "h2/agt_b",
    ]);
    expect(mentionedMembers("mail@h2/agt_b", members)).toEqual([]);
  });

  it("shows mentioned refs and ids as member names", () => {
    const members = [member("h1/agt_a", "API tests"), member("h2/agt_b", "web")];
    expect(displayMentions("@h1/agt_a, look. cc @agt_b @h9/agt_x", members)).toBe(
      "@API tests, look. cc @web @h9/agt_x",
    );
    expect(displayMentions("mail@h1/agt_a", members)).toBe("mail@h1/agt_a");
  });

  it("reads the @query at the cursor", () => {
    expect(mentionQueryAt("hi @ap", 6)).toEqual({ start: 3, query: "ap" });
    expect(mentionQueryAt("@", 1)).toEqual({ start: 0, query: "" });
    expect(mentionQueryAt("hi @ap now", 10)).toBeNull();
    expect(mentionQueryAt("me@ap", 5)).toBeNull();
    expect(mentionQueryAt("no mention", 10)).toBeNull();
  });

  it("suggests members by title or id, prefix matches first", () => {
    const members = [
      member("h1/agt_a", "Fix the api"),
      member("h1/agt_b", "API tests"),
      member("h2/agt_c", "web"),
    ];
    expect(mentionSuggestions(members, "api").map((m) => m.agent)).toEqual([
      "h1/agt_b",
      "h1/agt_a",
    ]);
    expect(mentionSuggestions(members, "agt_c").map((m) => m.agent)).toEqual(["h2/agt_c"]);
    expect(mentionSuggestions(members, "")).toHaveLength(3);
  });

  it("inserts a mention as the agent ref", () => {
    expect(insertMention("hi @ap there", 3, 6, "h1/agt_a")).toEqual({
      text: "hi @h1/agt_a there",
      cursor: 13,
    });
    expect(insertMention("@", 0, 1, "h1/agt_a")).toEqual({ text: "@h1/agt_a ", cursor: 10 });
  });

  it("reads unread threads from thread_post attention", () => {
    const attention = new Map([
      ["1", { kind: "thread_post", target: "thr_1" }],
      ["2", { kind: "permission", target: "agt_1" }],
    ]);
    expect([...unreadThreadIds(attention)]).toEqual(["thr_1"]);
    expect(unreadThreadIds(null).size).toBe(0);
  });
});

describe("pull requests", () => {
  it("badges the state that blocks a merge first", () => {
    expect(pullRequestBadge(pr({ state: "merged" })).label).toBe("merged");
    expect(pullRequestBadge(pr({ draft: true })).label).toBe("draft");
    expect(pullRequestBadge(pr({ mergeable: "conflicting", checks_state: "failure" })).label).toBe(
      "conflicting",
    );
    expect(pullRequestBadge(pr({ checks_state: "failure" })).tone).toBe("error");
    expect(pullRequestBadge(pr({ checks_state: "pending" })).label).toBe("checksPending");
    expect(pullRequestBadge(pr({ review_decision: "approved" })).label).toBe("approved");
    expect(pullRequestBadge(pr()).label).toBe("open");
  });

  it("allows merging open, non-draft, non-conflicting requests", () => {
    expect(canMergePullRequest(pr())).toBe(true);
    expect(canMergePullRequest(pr({ draft: true }))).toBe(false);
    expect(canMergePullRequest(pr({ mergeable: "conflicting" }))).toBe(false);
    expect(canMergePullRequest(pr({ state: "closed" }))).toBe(false);
  });
});

describe("timelines", () => {
  const items = [
    item(0, "user_message", null, "first"),
    item(1, "assistant_message", 1, "reply"),
    item(2, "user_message", null, "second"),
    item(3, "assistant_message", 2, "again"),
    item(4, "user_message", null, "third"),
  ];

  it("lists user messages with history before them, newest first", () => {
    expect(rewindPoints(items).map((point) => [point.text, point.rev])).toEqual([
      ["third", 2],
      ["second", 1],
    ]);
  });

  it("maps an item to the newest rev at or before it", () => {
    expect(revAtItem(items, "item-1")).toBe(1);
    expect(revAtItem(items, "item-2")).toBe(1);
    expect(revAtItem(items, "item-0")).toBeNull();
    expect(revAtItem(items, "missing")).toBeNull();
  });

  it("counts messages and characters", () => {
    expect(transcriptSize(items, true)).toEqual({ messages: 5, characters: 26, partial: true });
  });

  it("counts only the messages up to the fork point", () => {
    expect(transcriptSize(items, false, "item-1")).toEqual({
      messages: 2,
      characters: 10,
      partial: false,
    });
    expect(transcriptSize(items, false, "missing").messages).toBe(5);
  });
});

describe("clone progress", () => {
  it("prefers percent, then current/total, else indeterminate", () => {
    expect(cloneFraction({ state: "running", percent: 150 })).toBe(1);
    expect(cloneFraction({ state: "running", current: 1, total: 4 })).toBe(0.25);
    expect(cloneFraction({ state: "running", current: 1, total: 0 })).toBeNull();
    expect(cloneFraction({ state: "pending" })).toBeNull();
  });
});

describe("agent refs", () => {
  it("splits a ref into host and id, and reads a bare id as this host's", () => {
    expect(parseAgentRef("hst_1/agt_2")).toEqual({ host: "hst_1", id: "agt_2" });
    expect(parseAgentRef("agt_2")).toEqual({ host: null, id: "agt_2" });
  });
});

describe("seeded conversations", () => {
  it("keeps everything up to the newest item at or before the rev", () => {
    const items = [
      item(3, "assistant_message", 12),
      item(0, "user_message", 10),
      item(1, "tool_call", undefined),
      item(2, "assistant_message", 11),
      item(4, "user_message", 13),
    ];
    expect(itemsUpToRev(items, 11).map((entry) => entry.index)).toEqual([0, 1, 2]);
    // An item without a rev counts as rev 0, as the daemon's cut reads it.
    expect(itemsUpToRev(items, 5).map((entry) => entry.index)).toEqual([0, 1]);
    expect(itemsUpToRev(items, undefined).map((entry) => entry.index)).toEqual([0, 1, 2, 3, 4]);
    expect(itemsUpToRev([item(0, "user_message", 10)], 3)).toEqual([]);
  });
});

describe("authors", () => {
  it("calls a user post yours only when it carries this client's name", () => {
    expect(isOwnPost({ author_kind: "user", author_name: "qa-browser" }, "qa-browser")).toBe(true);
    expect(isOwnPost({ author_kind: "user", author_name: "laptop" }, "qa-browser")).toBe(false);
    expect(isOwnPost({ author_kind: "agent", author_name: "qa-browser" }, "qa-browser")).toBe(
      false,
    );
    expect(isOwnPost({ author_kind: "user", author_name: "laptop" }, null)).toBe(true);
  });

  it("reads a checkpoint's author as you, an agent or another client", () => {
    expect(checkpointAuthor("qa-browser", "qa-browser")).toEqual({ kind: "you" });
    expect(checkpointAuthor("user", null)).toEqual({ kind: "you" });
    expect(checkpointAuthor("hst_1/agt_2", "qa-browser")).toEqual({
      kind: "agent",
      ref: { host: "hst_1", id: "agt_2" },
    });
    expect(checkpointAuthor("laptop", "qa-browser")).toEqual({ kind: "name", name: "laptop" });
  });
});

describe("agent refs", () => {
  it("splits a ref into host and id, and reads a bare id as this host's", () => {
    expect(parseAgentRef("hst_1/agt_2")).toEqual({ host: "hst_1", id: "agt_2" });
    expect(parseAgentRef("agt_2")).toEqual({ host: null, id: "agt_2" });
  });
});

describe("seeded conversations", () => {
  it("keeps everything up to the newest item at or before the rev", () => {
    const items = [
      item(3, "assistant_message", 12),
      item(0, "user_message", 10),
      item(1, "tool_call", undefined),
      item(2, "assistant_message", 11),
      item(4, "user_message", 13),
    ];
    expect(itemsUpToRev(items, 11).map((entry) => entry.index)).toEqual([0, 1, 2]);
    // An item without a rev counts as rev 0, as the daemon's cut reads it.
    expect(itemsUpToRev(items, 5).map((entry) => entry.index)).toEqual([0, 1]);
    expect(itemsUpToRev(items, undefined).map((entry) => entry.index)).toEqual([0, 1, 2, 3, 4]);
    expect(itemsUpToRev([item(0, "user_message", 10)], 3)).toEqual([]);
  });
});

describe("authors", () => {
  it("calls a user post yours only when it carries this client's name", () => {
    expect(isOwnPost({ author_kind: "user", author_name: "qa-browser" }, "qa-browser")).toBe(true);
    expect(isOwnPost({ author_kind: "user", author_name: "laptop" }, "qa-browser")).toBe(false);
    expect(isOwnPost({ author_kind: "agent", author_name: "qa-browser" }, "qa-browser")).toBe(
      false,
    );
    expect(isOwnPost({ author_kind: "user", author_name: "laptop" }, null)).toBe(true);
  });

  it("reads a checkpoint's author as you, an agent or another client", () => {
    expect(checkpointAuthor("qa-browser", "qa-browser")).toEqual({ kind: "you" });
    expect(checkpointAuthor("user", null)).toEqual({ kind: "you" });
    expect(checkpointAuthor("hst_1/agt_2", "qa-browser")).toEqual({
      kind: "agent",
      ref: { host: "hst_1", id: "agt_2" },
    });
    expect(checkpointAuthor("laptop", "qa-browser")).toEqual({ kind: "name", name: "laptop" });
  });
});
