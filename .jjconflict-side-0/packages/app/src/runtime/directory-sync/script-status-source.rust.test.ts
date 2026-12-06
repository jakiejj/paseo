import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import type { WireTerminal } from "@/subscriptions/wire";
import { createScriptStatusSource } from "./script-status-source.rust";
import type { ScriptStatusUpdate } from "./script-status-source-contract";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => serverId,
}));

const HOST = "h-scripts-1";

function terminal(running: boolean): WireTerminal {
  return {
    id: "t1",
    workspace_id: "w1",
    title: "dev",
    cols: 80,
    rows: 24,
    running,
    script: "dev",
    created_at: 1,
    ...(running ? {} : { exit_code: 1 }),
  };
}

function fakeHost() {
  let running = false;
  let terminals: TopicHandlers | null = null;
  const calls: unknown[] = [];
  const source: TopicSource = {
    subscribe(topic, _params, handlers) {
      if (topic === "terminals") terminals = handlers;
      return { close: () => {} };
    },
    call: async (method, params) => {
      calls.push({ method, params });
      return [{ name: "dev", command: "npm run dev", ...(running ? { terminal_id: "t1" } : {}) }];
    },
  };
  subscriptions.setSource(HOST, source);
  return {
    client: { rustTopicSource: () => source } as unknown as DaemonClient,
    calls,
    terminals: () => terminals!,
    setRunning: (value: boolean) => (running = value),
  };
}

afterEach(() => subscriptions.setSource(HOST, null));

describe("Rust script status source", () => {
  it("re-lists a workspace's scripts when its script terminal starts or exits", async () => {
    const host = fakeHost();
    const scripts = createScriptStatusSource(HOST, host.client);
    const updates: ScriptStatusUpdate[] = [];
    let ready = 0;
    const watch = scripts.watch({ ready: () => (ready += 1), update: (u) => updates.push(u) });

    host.terminals().snapshot([], { resumed: false });
    await watch.ready;
    expect(ready).toBe(1);
    expect(await scripts.fetch("w1")).toEqual([
      expect.objectContaining({ scriptName: "dev", lifecycle: "stopped", exitCode: null }),
    ]);

    host.setRunning(true);
    host.terminals().delta({ op: "upsert", item: terminal(true) });
    await vi.waitFor(() => expect(updates).toHaveLength(1));
    expect(updates[0]).toMatchObject({
      workspaceId: "w1",
      scripts: [{ lifecycle: "running", terminalId: "t1" }],
    });

    // A change that leaves `running` alone does not re-list.
    host.terminals().delta({ op: "upsert", item: { ...terminal(true), title: "renamed" } });
    host.setRunning(false);
    host.terminals().delta({ op: "upsert", item: terminal(false) });
    await vi.waitFor(() => expect(updates).toHaveLength(2));
    expect(updates[1].scripts).toEqual([
      expect.objectContaining({ lifecycle: "stopped", exitCode: 1, terminalId: null }),
    ]);
    expect(host.calls).toHaveLength(3);
    expect(host.calls[0]).toEqual({ method: "script.list", params: { workspace_id: "w1" } });
    watch.release();
  });
});
