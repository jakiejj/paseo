/** @vitest-environment jsdom */
import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Agent } from "@/stores/session-store";
import { useSessionStore } from "@/stores/session-store";
import { useParentAgent } from "./use-parent-agent";

const mocks = vi.hoisted(() => ({
  navigateToAgent: vi.fn(),
  leaveSheet: false,
}));

vi.mock("@/agent-presentation", () => ({
  useAgentDescriptor: () => ({ label: "Parent", icon: () => null, statusBucket: null }),
}));

vi.mock("@/screens/workspace/sheet-pane", () => ({
  useLeaveSheet: () => () => mocks.leaveSheet,
}));

vi.mock("@/utils/navigate-to-agent", () => ({
  navigateToAgent: mocks.navigateToAgent,
}));

const SERVER_ID = "server-1";
const PARENT_ID = "parent-1";

function parentAgent(archivedAt: Date | null): Agent {
  return {
    serverId: SERVER_ID,
    id: PARENT_ID,
    provider: "codex",
    status: "idle",
    turn: { phase: "idle", cancellationRequestId: null },
    title: "Parent",
    cwd: "/repo",
    workspaceId: "workspace-1",
    createdAt: new Date("2026-01-01T00:00:00.000Z"),
    updatedAt: new Date("2026-01-01T00:00:00.000Z"),
    lastActivityAt: new Date("2026-01-01T00:00:00.000Z"),
    lastUserMessageAt: null,
    archivedAt,
    parentAgentId: null,
    labels: {},
    requiresAttention: false,
    capabilities: {
      supportsStreaming: true,
      supportsSessionPersistence: true,
      supportsDynamicModes: true,
      supportsMcpServers: true,
      supportsReasoningStream: true,
      supportsToolInvocations: true,
    },
    currentModeId: null,
    availableModes: [],
    persistence: null,
    runtimeInfo: { provider: "codex", sessionId: null },
    model: null,
    thinkingOptionId: null,
    pendingPermissions: [],
    background: false,
    attentionReason: null,
    attentionTimestamp: null,
  };
}

function seedParent(archivedAt: Date | null): void {
  useSessionStore.getState().initializeSession(SERVER_ID, null);
  useSessionStore.getState().setAgents(SERVER_ID, new Map([[PARENT_ID, parentAgent(archivedAt)]]));
}

describe("useParentAgent", () => {
  beforeEach(() => {
    mocks.navigateToAgent.mockReset();
    mocks.leaveSheet = false;
  });

  afterEach(() => {
    useSessionStore.getState().clearSession(SERVER_ID);
  });

  it("pins an archived parent when opening it from its child", () => {
    seedParent(new Date("2026-02-01T00:00:00.000Z"));
    const { result } = renderHook(() =>
      useParentAgent({ serverId: SERVER_ID, agentId: PARENT_ID }),
    );

    act(() => result.current.open());

    expect(mocks.navigateToAgent).toHaveBeenCalledWith({
      serverId: SERVER_ID,
      agentId: PARENT_ID,
      pin: true,
    });
  });

  it("keeps normal parent navigation unpinned", () => {
    seedParent(null);
    const { result } = renderHook(() =>
      useParentAgent({ serverId: SERVER_ID, agentId: PARENT_ID }),
    );

    act(() => result.current.open());

    expect(mocks.navigateToAgent).toHaveBeenCalledWith({
      serverId: SERVER_ID,
      agentId: PARENT_ID,
    });
  });

  it("still leaves the parent sheet without navigating", () => {
    mocks.leaveSheet = true;
    seedParent(new Date("2026-02-01T00:00:00.000Z"));
    const { result } = renderHook(() =>
      useParentAgent({ serverId: SERVER_ID, agentId: PARENT_ID }),
    );

    act(() => result.current.open());

    expect(mocks.navigateToAgent).not.toHaveBeenCalled();
  });
});
