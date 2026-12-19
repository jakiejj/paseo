/**
 * @vitest-environment jsdom
 */
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { RewindComposerRestoreProvider } from "@/components/rewind/composer-restore";
import type { AgentInputDraft } from "@/composer/draft/input-draft";
import type { TopicSource } from "@/subscriptions/source";
import { navigateToWorkspace } from "@/stores/navigation-active-workspace-store";
import { undoRustRewind, useRustRewind } from "./rewind";

vi.mock("@/stores/navigation-active-workspace-store", () => ({
  navigateToWorkspace: vi.fn(),
  navigateToLastWorkspace: vi.fn(),
}));

const AGENT = "agt_1";
const TIMELINE = [
  {
    id: "u1",
    agent_id: AGENT,
    index: 0,
    kind: "user_message",
    data: { text: "first ask" },
    done: true,
    created_at: 1,
    rev: 1,
  },
  {
    id: "a1",
    agent_id: AGENT,
    index: 1,
    kind: "assistant_message",
    data: { text: "Echo" },
    done: true,
    created_at: 2,
    rev: 2,
  },
  {
    id: "u2",
    agent_id: AGENT,
    index: 2,
    kind: "user_message",
    data: { text: "second ask" },
    done: true,
    created_at: 3,
    rev: 3,
  },
  {
    id: "a2",
    agent_id: AGENT,
    index: 3,
    kind: "assistant_message",
    data: { text: "Echo 2" },
    done: true,
    created_at: 4,
    rev: 4,
  },
];
const AGENT_RECORD = {
  id: AGENT,
  workspace_id: "wks_1",
  provider: "fake",
  title: "first ask",
  status: "idle",
  capabilities: ["rewind"],
  archived: false,
};

interface Harness {
  calls: Array<[string, unknown]>;
  source: TopicSource;
}

function harness(): Harness {
  const calls: Array<[string, unknown]> = [];
  const source = {
    call: vi.fn(async (method: string, params: unknown) => {
      calls.push([method, params]);
      if (method === "agent.timeline.page") return { has_more: false, items: TIMELINE };
      if (method === "agent.rewind.undo") return { agent: AGENT_RECORD, restored_agents: [] };
      if (method === "agent.rewind") {
        return { agent: AGENT_RECORD, retired_items: 2, retired_agents: [] };
      }
      throw new Error(`unexpected ${method}`);
    }),
  } as unknown as TopicSource;
  return { calls, source };
}

function renderRewind(opts: { draft: string; messageId: string; h: Harness }) {
  const setText = vi.fn();
  const onRewindComplete = vi.fn();
  // The composer restores the rewound message only while its draft is empty.
  const restoreIfEmpty = vi.fn<AgentInputDraft["restoreIfEmpty"]>((input) => {
    if (opts.draft.length > 0) return false;
    setText(input.text);
    return true;
  });
  const client = new QueryClient({ defaultOptions: { mutations: { retry: false } } });
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>
      <RewindComposerRestoreProvider
        restoreIfEmpty={restoreIfEmpty}
        onRewindComplete={onRewindComplete}
      >
        {children}
      </RewindComposerRestoreProvider>
    </QueryClientProvider>
  );
  const hook = renderHook(
    () =>
      useRustRewind({
        source: opts.h.source,
        agentId: AGENT,
        messageId: opts.messageId,
        noRewindPointMessage: "no point",
      }),
    { wrapper },
  );
  return { hook, setText, onRewindComplete };
}

describe("useRustRewind", () => {
  beforeEach(() => {
    vi.mocked(navigateToWorkspace).mockReset();
  });

  it("rewinds the same agent in place and restores the message into an empty composer", async () => {
    const h = harness();
    const { hook, setText, onRewindComplete } = renderRewind({ draft: "", messageId: "u2", h });

    await act(() => hook.result.current.mutateAsync());

    expect(h.calls).toEqual([
      ["agent.timeline.page", { id: AGENT, limit: 500 }],
      ["agent.rewind", { id: AGENT, rev: 2 }],
    ]);
    expect(setText).toHaveBeenCalledWith("second ask");
    expect(onRewindComplete).toHaveBeenCalledWith(true);
    expect(navigateToWorkspace).not.toHaveBeenCalled();
  });

  it("keeps a draft the user already typed", async () => {
    const h = harness();
    const { hook, setText, onRewindComplete } = renderRewind({
      draft: "half a thought",
      messageId: "u2",
      h,
    });

    await act(() => hook.result.current.mutateAsync());

    expect(setText).not.toHaveBeenCalled();
    expect(onRewindComplete).toHaveBeenCalledWith(false);
    expect(navigateToWorkspace).not.toHaveBeenCalled();
  });

  it("refuses a message with no history before it, and rewinds nothing", async () => {
    const h = harness();
    const { hook, setText } = renderRewind({ draft: "", messageId: "u1", h });

    await expect(act(() => hook.result.current.mutateAsync())).rejects.toThrow("no point");
    expect(h.calls.map(([method]) => method)).toEqual(["agent.timeline.page"]);
    expect(setText).not.toHaveBeenCalled();
  });

  it("undoes the rewind through agent.rewind.undo, on the same agent", async () => {
    const h = harness();
    await undoRustRewind(h.source, AGENT);
    expect(h.calls).toEqual([["agent.rewind.undo", { id: AGENT }]]);
  });
});
