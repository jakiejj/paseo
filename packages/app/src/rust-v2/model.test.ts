import { describe, expect, it } from "vitest";
import { withdrawQueueDraft } from "./queue-draft";
import opsFixture from "./fixtures/jj/ops.json";
import statusFixture from "./fixtures/jj/status.json";
import {
  ARCHIVE_WARNING_REVSET,
  archiveWarningParams,
  canMergePullRequest,
  changeIdParts,
  changeSubject,
  cloneFraction,
  canSquashResolution,
  conflictedChangeCount,
  firstConflictedChangeId,
  hasPushableWork,
  otherWorkingCopies,
  workspaceActionPolicy,
  groupOperations,
  isBehindTrunk,
  operationActor,
  stackChangeCount,
  summarizeOperation,
  unpushedChanges,
  displayMentions,
  insertMention,
  isOwnPost,
  itemsUpToRev,
  mentionedMembers,
  mentionQueryAt,
  mentionSuggestions,
  parseAgentRef,
  pullRequestBadge,
  revAtItem,
  forkBoundaryItemId,
  rewindPoints,
  sortQueue,
  threadsForWorkspace,
  transcriptSize,
  unreadThreadIds,
} from "./model";
import {
  operationsSchema,
  workspaceJjSchema,
  type Change,
  type Operation,
  type PullRequest,
  type QueuedPrompt,
  type Thread,
  type ThreadMember,
  type TimelineItem,
  type WorkspaceJj,
} from "./wire";

function item(index: number, kind: string, rev: number | undefined, text = ""): TimelineItem {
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
  it("saves images before withdrawing and restores the full text and provider settings", async () => {
    const order: string[] = [];
    const text = "🐾".repeat(250);
    const restored = await withdrawQueueDraft({
      read: async () => ({
        text,
        images: [{ mime: "image/png", base64: "AAAA" }],
        switch: {
          provider: "codex",
          model: "gpt",
          mode: "plan",
          options: { thought_level: "high", fast: "true" },
        },
      }),
      save: async ({ dataUrl }) => {
        order.push(dataUrl);
        return {
          id: "img",
          mimeType: "image/png",
          storageKey: "img",
          storageType: "native-file",
          createdAt: 1,
        };
      },
      withdraw: async () => {
        order.push("withdraw");
      },
    });
    expect(order).toEqual(["data:image/png;base64,AAAA", "withdraw"]);
    expect(restored.text).toBe(text);
    expect(restored.attachments).toMatchObject([{ kind: "image", metadata: { id: "img" } }]);
    expect(restored.providerSwitch).toEqual({
      provider: "codex",
      model: "gpt",
      modeId: "plan",
      thinkingOptionId: "high",
      providerOptions: { fast: "true" },
    });
  });

  it("leaves the row queued if saving an attachment fails", async () => {
    let removed = false;
    await expect(
      withdrawQueueDraft({
        read: async () => ({ text: "draft", images: [{ mime: "image/png", base64: "AAAA" }] }),
        save: async () => {
          throw new Error("no space");
        },
        withdraw: async () => {
          removed = true;
        },
      }),
    ).rejects.toThrow("no space");
    expect(removed).toBe(false);
  });

  it("does not return a draft when the host started sending it during editing", async () => {
    await expect(
      withdrawQueueDraft({
        read: async () => ({ text: "late", images: [] }),
        save: async () => {
          throw new Error("unexpected save");
        },
        withdraw: async () => {
          throw new Error("already sent");
        },
      }),
    ).rejects.toThrow("already sent");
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
    expect(sortQueue([prompt("b", 2), prompt("a", 1)]).map((entry) => entry.id)).toEqual([
      "a",
      "b",
    ]);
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
    item(0, "user_message", undefined, "first"),
    item(1, "assistant_message", 1, "reply"),
    item(2, "user_message", undefined, "second"),
    item(3, "assistant_message", 2, "again"),
    item(4, "user_message", undefined, "third"),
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

  it("forks a turn that ended without a reply at its own end", () => {
    const toolOnly = [
      item(0, "user_message", undefined, "first"),
      item(1, "tool_call", 1),
      item(2, "user_message", undefined, "second"),
      item(3, "assistant_message", 2, "later"),
    ];
    const id = forkBoundaryItemId(toolOnly, { boundaryCursor: { epoch: "rs", seq: 1 } });
    expect(id).toBe("item-1");
    expect(revAtItem(toolOnly, id ?? "")).toBe(1);
    expect(
      forkBoundaryItemId(toolOnly, {
        boundaryCursor: { epoch: "rs", seq: 1 },
        boundaryMessageId: "item-3",
      }),
    ).toBe("item-3");
    expect(forkBoundaryItemId(toolOnly, { boundaryMessageId: "item-3" })).toBe("item-3");
    expect(forkBoundaryItemId(toolOnly, undefined)).toBeUndefined();
    expect(
      forkBoundaryItemId(toolOnly, { boundaryCursor: { epoch: "rs", seq: 9 } }),
    ).toBeUndefined();
  });

  it("rewinds before a steered message even if an earlier tool row was updated later", () => {
    const timeline = [
      item(0, "user_message", 1, "first"),
      item(1, "tool_call", 5),
      item(2, "user_message", 4, "steered"),
    ];

    expect(rewindPoints(timeline).map((point) => [point.text, point.rev])).toEqual([
      ["steered", 3],
    ]);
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
});

// ---------------------------------------------------------------- jj

function change(changeId: string, overrides: Partial<Change> = {}): Change {
  return {
    change_id: changeId,
    short_change_id: changeId.slice(0, 1),
    commit_id: `${changeId}-commit`,
    parents: [],
    description: "",
    author: { name: "Dev", email: "dev@example.com", at: 0 },
    empty: false,
    conflict: false,
    divergent: false,
    immutable: false,
    conflicted_paths: [],
    bookmarks: [],
    working_copies: [],
    ...overrides,
  };
}

function op(description: string, overrides: Partial<Operation> = {}): Operation {
  return {
    id: `${description.length}`.padEnd(128, "0"),
    short_id: "4bd5f57f5d7f",
    parents: [],
    description,
    workspace_name: "default",
    username: "dev",
    at: 0,
    is_snapshot: description === "snapshot working copy",
    ...overrides,
  };
}

const trunk = change("vurzpnstwwlvntszovlqslulkxynxwyt", {
  short_change_id: "v",
  description: "Change b to X on trunk\n",
  bookmarks: ["main"],
  immutable: true,
});

function jjStatus(overrides: Partial<WorkspaceJj> = {}): WorkspaceJj {
  return {
    workspace_id: "wsp_main",
    op_id: "op",
    working_copy: change("omqrpuxknsywslwtwknnzlrmnmooyrww", { parents: [trunk.change_id] }),
    stack: [],
    trunk,
    files: [],
    conflicts: [],
    stale: false,
    divergent: false,
    ...overrides,
  };
}

describe("changes", () => {
  it("splits a change id into its unique prefix and the rest jj prints", () => {
    expect(
      changeIdParts({ change_id: "omqrpuxknsywslwtwknnzlrmnmooyrww", short_change_id: "o" }),
    ).toEqual({ prefix: "o", rest: "mqrpuxk" });
    expect(
      changeIdParts({
        change_id: "omqrpuxknsywslwtwknnzlrmnmooyrww",
        short_change_id: "omqrpuxkns",
      }),
    ).toEqual({ prefix: "omqrpuxkns", rest: "" });
  });

  it("reads the description's first line, or nothing when undescribed", () => {
    expect(changeSubject({ description: "Update README\n\nLonger body here.\n" })).toBe(
      "Update README",
    );
    expect(changeSubject({ description: "" })).toBeNull();
    expect(changeSubject({ description: "\n  \n" })).toBeNull();
  });

  it("counts the stack and the working copy when it holds work", () => {
    const stack = [change("u"), change("r")];
    expect(stackChangeCount(jjStatus({ stack }))).toBe(3);
    const idle = change("o", { empty: true });
    expect(stackChangeCount(jjStatus({ stack, working_copy: idle }))).toBe(2);
    const described = change("o", { empty: true, description: "Next step\n" });
    expect(stackChangeCount(jjStatus({ stack, working_copy: described }))).toBe(3);
  });

  it("sees trunk move when the stack no longer starts on it", () => {
    const onTrunk = [change("u", { parents: ["r"] }), change("r", { parents: [trunk.change_id] })];
    expect(isBehindTrunk(jjStatus({ stack: onTrunk }))).toBe(false);
    const behind = [change("u", { parents: ["r"] }), change("r", { parents: ["old-trunk"] })];
    expect(isBehindTrunk(jjStatus({ stack: behind }))).toBe(true);
    expect(isBehindTrunk(jjStatus())).toBe(false);
    const wcBehind = change("o", { parents: ["old-trunk"] });
    expect(isBehindTrunk(jjStatus({ working_copy: wcBehind }))).toBe(true);
    // A merge change on top of trunk and another change is not behind.
    const merge = change("o", { parents: ["x", trunk.change_id] });
    expect(isBehindTrunk(jjStatus({ working_copy: merge }))).toBe(false);
  });

  it("counts conflicted changes once each", () => {
    const conflicts = [
      { change_id: "u", paths: ["app.txt"] },
      { change_id: "r", paths: ["app.txt", "b.txt"] },
      { change_id: "u", paths: ["c.txt"] },
    ];
    expect(conflictedChangeCount(jjStatus({ conflicts }))).toBe(2);
    expect(conflictedChangeCount(jjStatus())).toBe(0);
  });

  it("finds the oldest conflicted change for the alert's Show", () => {
    const stack = [change("u", { conflict: true }), change("r", { conflict: true }), change("q")];
    expect(firstConflictedChangeId(jjStatus({ stack }))).toBe("r");
    expect(firstConflictedChangeId(jjStatus())).toBeNull();
    const conflictedCopy = change("o", { conflict: true });
    expect(firstConflictedChangeId(jjStatus({ working_copy: conflictedCopy }))).toBe("o");
  });

  it("offers to squash a resolution only when @ fixes its conflicted parent", () => {
    const parent = change("u", { conflict: true });
    const resolving = change("o", { parents: ["u"], empty: false });
    expect(canSquashResolution(jjStatus({ stack: [parent], working_copy: resolving }))).toBe(true);
    // Nothing edited yet.
    const idle = change("o", { parents: ["u"], empty: true });
    expect(canSquashResolution(jjStatus({ stack: [parent], working_copy: idle }))).toBe(false);
    // Still conflicted.
    const stillConflicted = change("o", { parents: ["u"], conflict: true });
    expect(canSquashResolution(jjStatus({ stack: [parent], working_copy: stillConflicted }))).toBe(
      false,
    );
    // The parent has no conflict.
    const clean = change("u");
    expect(canSquashResolution(jjStatus({ stack: [clean], working_copy: resolving }))).toBe(false);
  });

  it("names the other workspaces whose working copy a change is", () => {
    expect(otherWorkingCopies({ working_copies: ["wsp_main", "wsp_alpha"] }, "wsp_main")).toEqual([
      "wsp_alpha",
    ]);
    expect(otherWorkingCopies({ working_copies: ["wsp_main"] }, "wsp_main")).toEqual([]);
  });

  function primaryWorkspaceAction(status: WorkspaceJj) {
    return workspaceActionPolicy(status).primary;
  }

  it("leads the header with Commit, then Rebase, then Push", () => {
    const file = { path: "a.txt", status: "modified", conflict: false };
    const idle = change("o", { empty: true, parents: [trunk.change_id] });
    const behind = change("o", { empty: true, parents: ["old-trunk"] });
    expect(primaryWorkspaceAction(jjStatus({ files: [file] }))).toBe("commit");
    expect(primaryWorkspaceAction(jjStatus({ working_copy: behind }))).toBe("rebase");
    expect(primaryWorkspaceAction(jjStatus({ working_copy: idle, stack: [] }))).toBe("commit");
    const stacked = [change("u", { parents: [trunk.change_id] })];
    expect(
      primaryWorkspaceAction(
        jjStatus({ working_copy: { ...idle, parents: ["u"] }, stack: stacked }),
      ),
    ).toBe("push");
    // Changed files win over a moved trunk.
    expect(primaryWorkspaceAction(jjStatus({ files: [file], working_copy: behind }))).toBe(
      "commit",
    );
  });

  it("does not offer Push for a clean tip over a conflicted ancestor", () => {
    const status = jjStatus({
      working_copy: change("o", { empty: true, parents: ["u"] }),
      stack: [
        change("u", { parents: ["r"] }),
        change("r", { parents: [trunk.change_id], conflict: true }),
      ],
      conflicts: [{ change_id: "r", paths: ["a.txt"] }],
    });
    expect(hasPushableWork(status)).toBe(false);
    expect(primaryWorkspaceAction(status)).not.toBe("push");
  });

  it("only pushes non-empty committed changes", () => {
    const idle = change("o", { empty: true });
    expect(hasPushableWork(jjStatus({ working_copy: idle }))).toBe(false);
    expect(hasPushableWork(jjStatus({ working_copy: idle, stack: [change("u")] }))).toBe(true);
    expect(hasPushableWork(jjStatus({ working_copy: change("o") }))).toBe(false);
  });

  it("stops offering Push once the destination is synced at the committed tip", () => {
    const tip = change("u", { parents: [trunk.change_id] });
    const bookmark = {
      name: "main",
      change_id: tip.change_id,
      conflict: false,
      remotes: [
        {
          remote: "fork",
          tracked: true,
          synced: true,
          change_id: tip.change_id,
          commit_id: tip.commit_id,
        },
      ],
    };
    const status = jjStatus({
      stack: [change("e", { empty: true }), tip],
      bookmark,
      action_remotes: { fetch: true, push: ["fork"] },
    });
    expect(hasPushableWork(status)).toBe(false);
    expect(hasPushableWork({ ...status, stack: [change("v", { commit_id: "new" }), tip] })).toBe(
      true,
    );
    expect(hasPushableWork({ ...status, action_remotes: { fetch: true, push: ["origin"] } })).toBe(
      true,
    );
    expect(
      workspaceActionPolicy({ ...status, action_remotes: { fetch: false, push: [] } }),
    ).toMatchObject({ push: false, fetch: false });
    expect(
      hasPushableWork({
        ...status,
        bookmark: {
          ...bookmark,
          remotes: [{ ...bookmark.remotes[0], synced: false, commit_id: "before-rewrite" }],
        },
      }),
    ).toBe(true);
  });
});

describe("archive warning", () => {
  it("asks jj for work in the workspace that is on no remote", () => {
    expect(ARCHIVE_WARNING_REVSET).toBe("trunk()..@ ~ empty() ~ ::remote_bookmarks()");
    expect(archiveWarningParams("wsp_a")).toEqual({
      workspace_id: "wsp_a",
      revset: ARCHIVE_WARNING_REVSET,
      limit: 100,
    });
  });

  it("lists the unpushed changes newest first, undescribed ones included", () => {
    const changes = [
      change("u", { description: "Update README\n" }),
      change("o", { description: "" }),
    ];
    expect(unpushedChanges(changes)).toEqual({
      count: 2,
      subjects: ["Update README", null],
    });
    expect(unpushedChanges([])).toBeNull();
  });
});

function rowIds(row: ReturnType<typeof groupOperations>[number]): string {
  if (row.kind === "op") return row.op.id;
  return row.ops.map((entry) => entry.id).join("+");
}

describe("operations", () => {
  it("names the jj command behind each operation", () => {
    const cases: [Operation, ReturnType<typeof summarizeOperation>][] = [
      [op("snapshot working copy"), { action: "snapshot" }],
      [
        op("commit 48e88d12ad1d405ddcfd67a336d371ce3cc80d1a", {
          args: "jj commit -m 'Fix flaky test'",
        }),
        { action: "commit", message: "Fix flaky test" },
      ],
      [
        op("describe commit f4a52f01c3eba01e57d47255b1f0bb3a9f3981ae", {
          args: "jj describe -m 'Update README\n \nLonger body here.'",
        }),
        { action: "describe", message: "Update README" },
      ],
      [op("new empty commit", { args: "jj new" }), { action: "new" }],
      [
        op("new empty commit", { args: "jj new main -m 'Change b to X on trunk'" }),
        { action: "new", message: "Change b to X on trunk" },
      ],
      [op("edit commit 5839bb8c4f40d28d54bf6724efca35329413eacb"), { action: "edit" }],
      [
        op("rebase commit ffd04275920b915befbb4297e80162e0b323d71e and descendants"),
        { action: "rebase" },
      ],
      [op("rebase 3 commits and their descendants"), { action: "rebase", count: 3 }],
      [op("squash commits into f218a5e90d0a70872e5a3ba17e929c266598e543"), { action: "squash" }],
      [op("split commit e792d9c31f1acba98cd967ad73f17f84e392c623"), { action: "split" }],
      [op("abandon commit 49e1777c409130fc5d0ae4da30b344690c3e8b56"), { action: "abandon" }],
      [op("abandon 4 commits"), { action: "abandon", count: 4 }],
      [
        op("Resolve conflicts in commit c5bb6c5d55026e7058e2490131d446d73829eae8"),
        { action: "resolve" },
      ],
      [
        op("point bookmark feature-x to commit c7519c9a2540d79292e0379f653787933b17c13a"),
        { action: "bookmarkSet", name: "feature-x" },
      ],
      [
        op("create bookmark main pointing to commit cd6a41d1f1fbd3e37c4c070856f1f09183ab8dff"),
        { action: "bookmarkCreate", name: "main" },
      ],
      [
        op("rename bookmark feature-x to feature-y"),
        { action: "bookmarkRename", name: "feature-x", to: "feature-y" },
      ],
      [op("delete bookmark feature-x"), { action: "bookmarkDelete", name: "feature-x" }],
      [op("track remote bookmark main@origin"), { action: "bookmarkTrack", name: "main@origin" }],
      [op("push bookmark feature-x to git remote origin"), { action: "push", name: "feature-x" }],
      [op("fetch from git remote(s) origin"), { action: "fetch", name: "origin" }],
      [op("undo: restore to operation 4e7f92bfaa77c5f5"), { action: "undo" }],
      [
        op(`revert operation ${"bcc86fa271e5".padEnd(128, "1")}`),
        { action: "revert", name: "bcc86fa271e5" },
      ],
      [
        op(`restore to operation ${"1316857b9160".padEnd(128, "2")}`),
        { action: "opRestore", name: "1316857b9160" },
      ],
      [op("add workspace 'paseo-alpha'"), { action: "workspaceAdd", name: "paseo-alpha" }],
      [
        op("create initial working-copy commit in workspace paseo-alpha"),
        { action: "workspaceAdd", name: "paseo-alpha" },
      ],
      [op("import git refs"), { action: "import" }],
      [op("import git head"), { action: "import" }],
      [
        op("restore into commit 0f3a9c2e"),
        { action: "other", text: "restore into commit 0f3a9c2e" },
      ],
    ];
    for (const [input, expected] of cases) {
      expect(summarizeOperation(input), input.description).toEqual(expected);
    }
  });

  it("reads -m in any of the forms jj records", () => {
    const commit = "commit 48e88d12ad1d405ddcfd67a336d371ce3cc80d1a";
    const message = (args: string) => summarizeOperation(op(commit, { args })).message;
    expect(message("jj commit --message 'Fix it'")).toBe("Fix it");
    expect(message("jj commit '--message=Fix it'")).toBe("Fix it");
    expect(message('jj commit -m "Say \\"hi\\"" src/a.ts')).toBe('Say "hi"');
    expect(message("jj commit -m 'It'\\''s done'")).toBe("It's done");
    expect(message("jj commit src/a.ts")).toBeUndefined();
    expect(message("jj commit -m")).toBeUndefined();
  });

  it("tells agents, Paseo and people apart", () => {
    expect(operationActor(op("x", { username: "agt_0f3a", agent_id: "agt_0f3a" }))).toEqual({
      kind: "agent",
      agentId: "agt_0f3a",
    });
    expect(operationActor(op("x", { username: "paseo" }))).toEqual({ kind: "paseo" });
    expect(operationActor(op("x", { username: "jakie" }))).toEqual({
      kind: "user",
      name: "jakie",
    });
  });

  it("collapses runs of unlabelled snapshots", () => {
    const snapshot = (id: string, overrides: Partial<Operation> = {}) =>
      op("snapshot working copy", { id, ...overrides });
    const ops = [
      op("commit 1", { id: "c1" }),
      snapshot("s1"),
      snapshot("s2"),
      snapshot("s3"),
      op("describe commit 2", { id: "d1" }),
      snapshot("s4"),
      snapshot("s5", { label: "Before refactor", kind: "manual" }),
      snapshot("s6", { kind: "turn" }),
      snapshot("s7"),
    ];
    const rows = groupOperations(ops).map(rowIds);
    expect(rows).toEqual(["c1", "s1+s2+s3", "d1", "s4", "s5", "s6", "s7"]);
    expect(groupOperations([])).toEqual([]);
  });
});

describe("jj fixtures from jj 0.48", () => {
  const ops = operationsSchema.parse(opsFixture);
  const status = workspaceJjSchema.parse(statusFixture);

  it("names every operation jj wrote", () => {
    const summaries = ops.map((entry) => summarizeOperation(entry));
    expect(summaries.filter((summary) => summary.action === "other")).toEqual([]);
    expect(summaries).toContainEqual({ action: "commit", message: "Fix flaky test" });
    expect(summaries).toContainEqual({ action: "describe", message: "Alpha work" });
    expect(summaries).toContainEqual({ action: "push", name: "feature-x" });
  });

  it("keeps checkpoints out of snapshot runs", () => {
    const rows = groupOperations(ops);
    expect(rows.filter((row) => row.kind === "snapshots")).toEqual([]);
    expect(rows).toHaveLength(ops.length);
  });

  it("reads a conflicted stack", () => {
    expect(conflictedChangeCount(status)).toBe(3);
    expect(isBehindTrunk(status)).toBe(false);
    expect(stackChangeCount(status)).toBe(3);
  });
});
