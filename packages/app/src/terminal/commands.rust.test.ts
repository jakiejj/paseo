import { describe, expect, it, vi } from "vitest";
import type { TopicSource } from "@/subscriptions/source";
import {
  createHostTerminal,
  killHostTerminal,
  renameHostTerminal,
  sendHostTerminalInput,
} from "./commands.rust";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => serverId,
}));

type Params = Record<string, unknown>;
type Handler = (params: Params) => unknown;

function adapterOnly(): Promise<never> {
  return Promise.reject(new Error("the adapter no longer serves terminals"));
}

function createHost(methods: Record<string, Handler> = {}) {
  const calls: Array<{ method: string; params: Params }> = [];
  const handlers: Record<string, Handler> = {
    "workspace.list": () => [{ id: "w1", path: "/repo", archived: false }],
    ...methods,
  };
  const source: TopicSource = {
    subscribe: () => ({ close() {} }),
    async call(method, params) {
      const record: Params = typeof params === "object" && params !== null ? { ...params } : {};
      calls.push({ method, params: record });
      const handler = handlers[method];
      if (!handler) throw new Error(`no method ${method}`);
      return handler(record);
    },
  };
  const client = {
    rustTopicSource: () => source,
    createTerminal: adapterOnly,
    sendTerminalInput: adapterOnly,
    killTerminal: adapterOnly,
    renameTerminal: adapterOnly,
  };
  const callsTo = (method: string) =>
    calls.filter((call) => call.method === method).map((call) => call.params);
  return { client, callsTo };
}

const terminal = {
  id: "t1",
  workspace_id: "w1",
  title: "build",
  cols: 80,
  rows: 24,
  running: true,
  created_at: 1000,
};

describe("createHostTerminal", () => {
  it("finds the workspace from cwd and passes command, title and size", async () => {
    const host = createHost({ "terminal.create": () => terminal });
    const created = await createHostTerminal(host.client, {
      cwd: "/repo",
      name: "build",
      command: "npm",
      args: ["run", "build"],
      size: { rows: 24, cols: 80 },
    });
    expect(host.callsTo("terminal.create")).toEqual([
      {
        workspace_id: "w1",
        title: "build",
        command: "npm",
        args: ["run", "build"],
        cols: 80,
        rows: 24,
      },
    ]);
    expect(created).toMatchObject({
      error: null,
      terminal: {
        id: "t1",
        name: "build",
        cwd: "/repo",
        workspaceId: "w1",
        isScript: false,
        createdAt: new Date(1000).toISOString(),
      },
    });
  });

  it("uses a given workspace id and reports a refused spawn as an error", async () => {
    const host = createHost({
      "terminal.create": () => {
        throw new Error("spawn failed");
      },
    });
    const created = await createHostTerminal(host.client, { cwd: "/elsewhere", workspaceId: "w9" });
    expect(host.callsTo("workspace.list")).toEqual([]);
    expect(host.callsTo("terminal.create")).toEqual([{ workspace_id: "w9" }]);
    expect(created).toMatchObject({ terminal: null, error: "spawn failed" });
  });
});

describe("sendHostTerminalInput", () => {
  it("sends input and resizes with one stable client id", async () => {
    const host = createHost({
      "terminal.input": () => null,
      "terminal.resize": () => null,
    });
    sendHostTerminalInput(host.client, "t1", { type: "input", data: "ls\r" });
    sendHostTerminalInput(host.client, "t1", { type: "resize", rows: 30, cols: 100 });
    sendHostTerminalInput(host.client, "t1", {
      type: "resize",
      rows: 31,
      cols: 101,
      intent: "update",
    });
    await vi.waitFor(() => expect(host.callsTo("terminal.resize")).toHaveLength(2));
    expect(host.callsTo("terminal.input")).toEqual([{ id: "t1", data: "ls\r" }]);
    const [claim, update] = host.callsTo("terminal.resize");
    expect(claim).toMatchObject({ id: "t1", cols: 100, rows: 30, intent: "claim" });
    expect(update).toMatchObject({ id: "t1", cols: 101, rows: 31, intent: "update" });
    expect(typeof claim.client).toBe("string");
    expect(update.client).toBe(claim.client);
  });
});

describe("killHostTerminal", () => {
  it("removes the terminal so it leaves the list", async () => {
    const host = createHost({ "terminal.remove": () => null });
    expect(await killHostTerminal(host.client, "t1")).toMatchObject({
      terminalId: "t1",
      success: true,
    });
    expect(host.callsTo("terminal.remove")).toEqual([{ id: "t1" }]);
  });
});

describe("renameHostTerminal", () => {
  it("sends the trimmed title and reports a refusal", async () => {
    const host = createHost({ "terminal.rename": () => null });
    expect(
      await renameHostTerminal(host.client, { terminalId: "t1", title: "  logs " }),
    ).toMatchObject({ success: true, error: null });
    expect(host.callsTo("terminal.rename")).toEqual([{ id: "t1", title: "logs" }]);

    const refusing = createHost({
      "terminal.rename": () => {
        throw new Error("title is empty");
      },
    });
    expect(
      await renameHostTerminal(refusing.client, { terminalId: "t1", title: " " }),
    ).toMatchObject({ success: false, error: "title is empty" });
  });
});
