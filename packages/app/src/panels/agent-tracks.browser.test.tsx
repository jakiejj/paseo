import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type { PaseoAgentBackgroundWorkItem } from "@getpaseo/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ToastApi } from "@/components/toast-host";
import { ToastApiProvider } from "@/contexts/toast-api-context";
import { useSessionStore, type Agent } from "@/stores/session-store";
import { CoreRegistriesProvider } from "@/core-actions/testing";
import { AgentTracks } from "./agent-tracks";
import { workspaceRef } from "@/workspace/ref";
import { PaneProvider, type PaneContextValue } from "./pane-context";

const SERVER_ID = "rs-host";
const AGENT_ID = "agt_parent";

// The Rust daemon's app adapter: `agent.tasks` as background work, polled behind the feature flags
// the TypeScript daemon also advertises. See rust/app-adapter/src/daemon-client.ts.
const { rsAdapterClient } = vi.hoisted(() => {
  const task: PaseoAgentBackgroundWorkItem = {
    id: "task-1",
    kind: "shell",
    description: null,
    command: "npm run dev",
    startedAt: "2026-12-04T10:00:00.000Z",
    canStop: true,
    stopToken: "task-1",
  };
  return {
    rsAdapterClient: {
      getLastServerInfoMessage: () => ({
        features: { agentBackgroundWork: true, agentBackgroundWorkStop: true },
      }),
      listAgentBackgroundWork: vi.fn(async () => [task]),
      stopAgentBackgroundWork: vi.fn(async () => undefined),
      observeAgentBackgroundWork: () => ({
        subscribe: (observer: { snapshot(): void }) => observer.snapshot(),
        release: async () => undefined,
      }),
    },
  };
});

// The real background-work model, connected to the RS adapter client instead of the host runtime.
vi.mock("@/background-work/host", async (importOriginal) => {
  const real = await importOriginal<typeof import("@/background-work/host")>();
  return {
    createHostBackgroundWorkModel: (serverId: string, agentId: string) =>
      real.createHostBackgroundWorkModel(serverId, agentId, {
        getClient: () => rsAdapterClient,
        subscribe: () => () => undefined,
      }),
  };
});
// Neighbouring pills with their own data layers; this test is about the task and subagent pills.
vi.mock("@/plugins/buttons/view", () => ({
  PluginComposerPills: () => null,
  PluginHeaderButtons: () => null,
  usePluginWorkspaceMenu: () => null,
  useWidePluginHeaderButtonsMaxWidth: () => undefined,
}));
// A subagent row's sheet page needs the workspace's sheet-pane host; the summary row does not.
vi.mock("@/screens/workspace/sheet-pane/page", () => ({ useSheetPanePage: () => () => null }));
vi.mock("@/composer/diff-stat-pill", () => ({
  ComposerDiffStatPill: () => null,
  WorkspaceDiffStatPill: () => null,
}));

// The track reads the pane's workspace and tab id only; the toast API is never called here.
const PANE = { workspace: workspaceRef(SERVER_ID, "wsp_1"), tabId: "tab-1" } as PaneContextValue;
const PANE_TARGET = { kind: "agent", agentId: AGENT_ID } as const;
const TOAST_API = {} as ToastApi;
const queryClient = new QueryClient();

const TIMESTAMP = new Date("2026-12-04T10:00:00.000Z");

function rsAgent(id: string, parentAgentId: string | null): Agent {
  return {
    serverId: SERVER_ID,
    id,
    provider: "codex",
    status: "running",
    turn: { phase: "idle", cancellationRequestId: null },
    createdAt: TIMESTAMP,
    updatedAt: TIMESTAMP,
    lastUserMessageAt: null,
    lastActivityAt: TIMESTAMP,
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
    title: id,
    cwd: "/tmp/project",
    model: null,
    thinkingOptionId: undefined,
    requiresAttention: false,
    attentionReason: null,
    attentionTimestamp: null,
    archivedAt: null,
    parentAgentId,
    labels: parentAgentId ? { "paseo.parent-agent-id": parentAgentId } : {},
    projectPlacement: null,
  };
}

let root: Root | null = null;
let container: HTMLDivElement | null = null;

// App sources compile against the classic JSX runtime, which expects React on the global.
beforeEach(() => vi.stubGlobal("React", React));

afterEach(() => {
  act(() => root?.unmount());
  container?.remove();
  root = null;
  container = null;
  useSessionStore.getState().clearSession(SERVER_ID);
});

describe("AgentTracks on the Rust daemon", () => {
  it("shows the agent's background task and its subagents on one track row", async () => {
    const subagents = Array.from({ length: 22 }, (_, index) =>
      rsAgent(`agt_sub_${index}`, AGENT_ID),
    );
    useSessionStore.getState().initializeSession(SERVER_ID, null as unknown as DaemonClient);
    useSessionStore
      .getState()
      .setAgents(
        SERVER_ID,
        new Map([rsAgent(AGENT_ID, null), ...subagents].map((agent) => [agent.id, agent])),
      );

    container = document.body.appendChild(document.createElement("div"));
    root = createRoot(container);
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          {/* The track row's menu registers keys while open, which needs the app's registries. */}
          <CoreRegistriesProvider>
            <ToastApiProvider api={TOAST_API}>
              <PaneProvider value={PANE} target={PANE_TARGET}>
                <AgentTracks agentId={AGENT_ID} parentAddress={null} />
              </PaneProvider>
            </ToastApiProvider>
          </CoreRegistriesProvider>
        </QueryClientProvider>,
      );
    });
    await vi.waitFor(() =>
      expect(document.querySelector('[data-testid="background-work"]')).not.toBeNull(),
    );

    // One track row, holding both pills: the task and the subagents.
    const rows = document.querySelectorAll('[data-testid="composer-track-scroll"]');
    expect(rows).toHaveLength(1);
    const pills = document.querySelectorAll('[data-testid="background-work"]');
    expect(pills).toHaveLength(1);
    expect(rows[0]?.contains(pills[0] ?? null)).toBe(true);
    expect(rows[0]?.textContent).toContain("1 background task");
    expect(rows[0]?.textContent).toContain("22");
    expect(rsAdapterClient.listAgentBackgroundWork).toHaveBeenCalledWith(AGENT_ID);
  });
});
