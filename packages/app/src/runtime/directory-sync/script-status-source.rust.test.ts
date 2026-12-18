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
  const inventories = new Map<string, TopicHandlers>();
  let terminals: TopicHandlers | null = null;
  const calls: unknown[] = [];
  const source: TopicSource = {
    hasCapability: (name) => name === "workspace_scripts",
    subscribe(topic, params, handlers) {
      if (topic === "workspace.scripts")
        inventories.set((params as { workspace_id: string }).workspace_id, handlers);
      if (topic === "terminals") terminals = handlers;
      return { close: () => {} };
    },
    call: async (method, params) => {
      calls.push({ method, params });
      throw new Error("unexpected call");
    },
  };
  subscriptions.setSource(HOST, source);
  return {
    client: { rustTopicSource: () => source } as unknown as DaemonClient,
    calls,
    terminals: () => terminals!,
    inventories,
  };
}

afterEach(() => subscriptions.setSource(HOST, null));

describe("Rust script status source", () => {
  it("tracks trusted edits and runs in only the affected workspace without RPCs", async () => {
    const host = fakeHost();
    const scripts = createScriptStatusSource(HOST, host.client);
    const updates: ScriptStatusUpdate[] = [];
    let ready = 0;
    const watch = scripts.watch({ ready: () => (ready += 1), update: (u) => updates.push(u) });

    host.terminals().snapshot([], { resumed: false });
    await watch.ready;
    expect(ready).toBe(1);
    const initial = scripts.fetch("w1");
    host.inventories.get("w1")!.snapshot(["dev"], { resumed: false });
    const other = scripts.fetch("w2");
    host.inventories.get("w2")!.snapshot(["lint"], { resumed: false });
    await other;
    expect(await initial).toEqual([
      expect.objectContaining({ scriptName: "dev", lifecycle: "stopped", exitCode: null }),
    ]);

    host.terminals().delta({ op: "upsert", item: terminal(true) });
    await vi.waitFor(() => expect(updates).toHaveLength(1));
    expect(updates[0]).toMatchObject({
      workspaceId: "w1",
      scripts: [{ lifecycle: "running", terminalId: "t1" }],
    });

    // A change that leaves `running` alone does not re-list.
    host.terminals().delta({ op: "upsert", item: { ...terminal(true), title: "renamed" } });

    host.terminals().delta({ op: "upsert", item: terminal(false) });
    await vi.waitFor(() => expect(updates).toHaveLength(2));
    expect(updates[1].scripts).toEqual([
      expect.objectContaining({ lifecycle: "stopped", exitCode: 1, terminalId: null }),
    ]);
    host.terminals().delta({ op: "upsert", item: { ...terminal(true), id: "t2", created_at: 2 } });
    expect(updates.at(-1)?.scripts[0].terminalId).toBe("t2");
    host.terminals().delta({ op: "remove", id: "t2" });
    expect(updates.at(-1)?.scripts[0].exitCode).toBe(1);
    host.inventories.get("w1")!.delta(["build"]);
    expect(updates.at(-1)?.scripts[0].scriptName).toBe("build");
    host
      .terminals()
      .delta({ op: "upsert", item: { ...terminal(true), script: undefined, id: "shell" } });
    expect(updates.map((update) => update.workspaceId)).toEqual(Array(5).fill("w1"));
    expect(host.calls).toEqual([]);
    watch.release();
  });
});
