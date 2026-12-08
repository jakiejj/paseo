/**
 * @vitest-environment jsdom
 */
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { parentAddressLabels } from "@getpaseo/protocol/agent-labels";
import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useSessionStore, type Agent } from "@/stores/session-store";
import { normalizeAgentSnapshot, projectAgentSnapshot } from "@/utils/agent-snapshots";
import { useWorkspaceLayoutStore } from "@/stores/workspace-layout-store";
import { buildWorkspaceTabPersistenceKey } from "@/workspace-tabs/model";
import { useSubagentSheetTab } from "./sheet-tab";
import { selectSubagentsForParent, type ProviderSubagentRow, type SubagentRow } from "./select";

vi.mock("@react-native-async-storage/async-storage", () => {
  const storage = new Map<string, string>();
  return {
    default: {
      getItem: vi.fn(async (key: string) => storage.get(key) ?? null),
      setItem: vi.fn(async (key: string, value: string) => {
        storage.set(key, value);
      }),
      removeItem: vi.fn(async (key: string) => {
        storage.delete(key);
      }),
    },
  };
});

const SERVER_ID = "server-1";
const WORKSPACE_ID = "ws-main";
const AGENT_TIMESTAMP = new Date("2026-04-21T10:00:00.000Z");

const AGENT_DEFAULTS: Agent = {
  serverId: SERVER_ID,
  id: "agent",
  provider: "codex",
  status: "idle",
  turn: { phase: "idle", cancellationRequestId: null },
  createdAt: AGENT_TIMESTAMP,
  updatedAt: AGENT_TIMESTAMP,
  lastUserMessageAt: null,
  lastActivityAt: AGENT_TIMESTAMP,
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
  pendingPermissions: [],
  persistence: null,
  runtimeInfo: undefined,
  lastUsage: undefined,
  lastError: null,
  title: "Agent",
  cwd: "/repo/worktree",
  workspaceId: WORKSPACE_ID,
  model: null,
  thinkingOptionId: undefined,
  requiresAttention: false,
  attentionReason: null,
  attentionTimestamp: null,
  archivedAt: null,
  parentAgentId: null,
  labels: {},
  projectPlacement: null,
};

const workspaceKey = buildWorkspaceTabPersistenceKey({
  serverId: SERVER_ID,
  workspaceId: WORKSPACE_ID,
});
if (!workspaceKey) throw new Error("workspace key");

function seedParentWithChild(): SubagentRow {
  const parent: Agent = { ...AGENT_DEFAULTS, id: "parent", title: "Parent" };
  const child = normalizeAgentSnapshot(
    projectAgentSnapshot({
      ...AGENT_DEFAULTS,
      id: "child",
      title: "Child",
      labels: parentAddressLabels({ serverId: SERVER_ID, agentId: parent.id }),
    }),
    SERVER_ID,
  );
  useSessionStore.getState().initializeSession(SERVER_ID, null as unknown as DaemonClient);
  useSessionStore.getState().setAgents(
    SERVER_ID,
    new Map([
      [parent.id, parent],
      [child.id, child],
    ]),
  );
  const [row] = selectSubagentsForParent(
    useSessionStore.getState(),
    { serverId: SERVER_ID, parentAgentId: "parent" },
    new Set(),
  );
  if (!row) throw new Error("child row");
  return row;
}

afterEach(() => {
  useSessionStore.getState().clearSession(SERVER_ID);
  useWorkspaceLayoutStore.setState({
    layoutMode: "split-panes",
    layoutByWorkspace: {},
    sheetsByWorkspace: {},
    hiddenAgentIdsByWorkspace: {},
    pinnedAgentIdsByWorkspace: {},
  });
});

const providerChild: ProviderSubagentRow = {
  kind: "provider",
  id: "provider-child",
  parentAgentId: "parent",
  provider: "codex",
  title: "Provider child",
  description: null,
  subtitle: null,
  status: "running",
  requiresAttention: false,
  createdAt: AGENT_TIMESTAMP,
};
const providerTarget = {
  kind: "provider_subagent",
  parentAgentId: providerChild.parentAgentId,
  subagentId: providerChild.id,
} as const;

describe("useSubagentSheetTab", () => {
  it("leaves the managed child's row to open a normal tab on compact layouts", () => {
    const row = seedParentWithChild();
    useWorkspaceLayoutStore.getState().setLayoutMode("compact");

    const { result } = renderHook(() => useSubagentSheetTab(workspaceKey, "parent-tab")(row));
    expect(result.current).toBeNull();
  });

  it("re-renders a provider child's sheet as its existing tab opens and closes", () => {
    const store = useWorkspaceLayoutStore.getState();
    store.setLayoutMode("compact");
    const { result } = renderHook(() =>
      useSubagentSheetTab(workspaceKey, "parent-tab")(providerChild),
    );
    const sheet = result.current;
    expect(sheet?.tab.target).toEqual(providerTarget);
    expect(sheet?.policy.openAsTab).toBe(false);

    let tabId: string | null = null;
    act(() => {
      tabId = store.openTab({
        workspaceKey,
        target: providerTarget,
        intent: "reveal",
        asTab: true,
      });
    });
    expect(tabId).not.toBeNull();
    expect(result.current).toBeNull();

    act(() => {
      store.closeTab(workspaceKey, tabId ?? "");
    });
    expect(result.current?.tab.tabId).toBe(sheet?.tab.tabId);
  });

  it("hands a re-rendered provider child's row the same sheet", () => {
    useWorkspaceLayoutStore.getState().setLayoutMode("compact");
    const { result, rerender } = renderHook(() =>
      useSubagentSheetTab(workspaceKey, "parent-tab")(providerChild),
    );
    const first = result.current;
    rerender();

    expect(first).not.toBeNull();
    expect(result.current).toBe(first);
  });
});
