import { createClientCommands } from "../../../../rust/app-adapter/src/client-commands";
import { cloneProject } from "@/hooks/clone-project";
import { describe, expect, it, vi } from "vitest";
import type { TopicSource } from "@/subscriptions/source";
import {
  createHostTerminal,
  killHostTerminal,
  renameHostTerminal,
  sendHostTerminalInput,
} from "./commands";

vi.mock("@/subscriptions/host-key", () => {
  throw new Error("Plain client commands should not load cluster state");
});

it("uses plain TS clients without loading the RS runtime", async () => {
  const terminalResult = { requestId: "t", terminal: null, error: "no shell" };
  const client = {
    createTerminal: async () => terminalResult,
    cloneGithubProject: async () => ({
      requestId: "c",
      repo: "org/repo",
      checkoutPath: null,
      project: null,
      error: "already exists",
    }),
  };
  expect(await createHostTerminal(client, { serverId: "plain", cwd: "/repo" })).toEqual(
    terminalResult,
  );
  expect(
    await cloneProject({ client, serverId: "plain", repo: "org/repo", targetDirectory: "/work" }),
  ).toEqual({ project: null, error: "already exists" });
});

type Params = Record<string, unknown>;
type Handler = (params: Params) => unknown;

function createHost(methods: Record<string, Handler> = {}, supported = true) {
  const calls: Array<{ method: string; params: Params }> = [];
  const handlers: Record<string, Handler> = {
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
  const client = createClientCommands(
    () => source,
    () => "r",
    () => supported,
  );
  const callsTo = (method: string) =>
    calls.filter((call) => call.method === method).map((call) => call.params);
  return { client, callsTo, calls };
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
  it("sends cwd without a workspace lookup and passes command, title and size", async () => {
    const host = createHost({ "terminal.create": () => terminal });
    const created = await createHostTerminal(host.client, {
      cwd: "/repo",
      name: "build",
      command: "npm",
      args: ["run", "build"],
      size: { rows: 24, cols: 80 },
    });
    expect(host.calls).toHaveLength(1);
    expect(host.callsTo("terminal.create")).toEqual([
      {
        cwd: "/repo",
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

  it("asks for an update before sending cwd to an older host", async () => {
    const host = createHost({}, false);
    const result = await createHostTerminal(host.client, { cwd: "/repo" });
    expect(result.error).toMatch(/update/i);
    expect(host.calls).toEqual([]);
  });

  it("retries a rejected creation without an extra lookup", async () => {
    let attempt = 0;
    const host = createHost({
      "terminal.create": () => {
        if (++attempt === 1) throw new Error("outside workspace");
        return terminal;
      },
    });
    expect((await createHostTerminal(host.client, { cwd: "/bad" })).error).toBe(
      "outside workspace",
    );
    expect((await createHostTerminal(host.client, { cwd: "/repo" })).terminal?.id).toBe("t1");
    expect(host.calls.map((c) => c.method)).toEqual(["terminal.create", "terminal.create"]);
  });

  it("uses a given workspace id and reports a refused spawn as an error", async () => {
    const host = createHost({
      "terminal.create": () => {
        throw new Error("spawn failed");
      },
    });
    const created = await createHostTerminal(host.client, { cwd: "/elsewhere", workspaceId: "w9" });
    expect(host.callsTo("workspace.list")).toEqual([]);
    expect(host.callsTo("terminal.create")).toEqual([{ workspace_id: "w9", cwd: "/elsewhere" }]);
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
