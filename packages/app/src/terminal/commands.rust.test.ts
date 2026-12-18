import { createClientCommands } from "../../../../rust/app-adapter/src/client-commands";
import { cloneProject } from "@/hooks/clone-project";
import { describe, expect, it, vi } from "vitest";
import { DaemonConnectionError } from "../../../../rust/app-adapter/src/errors";
import type { CommandSource } from "../../../../rust/app-adapter/src/client-commands";
import type { Methods } from "../../../../rust/client-ts/src/generated/api";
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
type Command = Extract<keyof Methods, `terminal.${string}` | "project.clone.github">;

function createHost(methods: Record<string, Handler> = {}, supported: boolean | string[] = true) {
  const calls: Array<{ method: string; params: Params; timeoutMs?: number }> = [];
  const handlers: Record<string, Handler> = {
    ...methods,
  };
  const source: CommandSource = {
    async call<M extends Command>(
      method: M,
      params: Methods[M]["params"],
      options?: { timeoutMs?: number },
    ): Promise<Methods[M]["result"]> {
      const record: Params = typeof params === "object" && params !== null ? { ...params } : {};
      calls.push({ method, params: record, timeoutMs: options?.timeoutMs });
      const handler = handlers[method];
      if (!handler) throw new Error(`no method ${method}`);
      return handler(record) as Methods[M]["result"];
    },
  };
  const client = createClientCommands(
    () => source,
    () => "r",
    (capability) => (Array.isArray(supported) ? supported.includes(capability) : supported),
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
    const host = createHost({
      "terminal.session.create": () => ({
        terminal: {
          id: terminal.id,
          name: terminal.title,
          title: terminal.title,
          cwd: "/repo",
          workspaceId: terminal.workspace_id,
          createdAt: new Date(terminal.created_at).toISOString(),
          isScript: false,
          activity: null,
        },
        createdTerminal: terminal,
        requestId: "r",
        error: null,
      }),
    });
    const created = await createHostTerminal(host.client, {
      cwd: "/repo",
      name: "build",
      command: "npm",
      args: ["run", "build"],
      size: { rows: 24, cols: 80 },
    });
    expect(host.calls).toHaveLength(1);
    expect(host.callsTo("terminal.session.create")).toEqual([
      {
        cwd: "/repo",
        name: "build",
        command: "npm",
        args: ["run", "build"],
        size: { rows: 24, cols: 80 },
        requestId: "r",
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
    const host = createHost({}, ["terminal_session_commands"]);
    const result = await createHostTerminal(host.client, { cwd: "/repo" });
    expect(result.error).toMatch(/update/i);
    expect(host.calls).toEqual([]);
  });

  it("requires both terminal capabilities and rejects unsupported initial colors before a call", async () => {
    const noCwd = createHost({}, ["terminal_session_commands"]);
    expect((await createHostTerminal(noCwd.client, { cwd: "/repo" })).error).toMatch(/update/i);
    expect(noCwd.calls).toEqual([]);

    const noSessions = createHost({}, ["terminal_create_cwd"]);
    expect((await createHostTerminal(noSessions.client, { cwd: "/repo" })).error).toMatch(
      /update/i,
    );
    expect(noSessions.calls).toEqual([]);

    const noPalette = createHost({}, ["terminal_create_cwd", "terminal_session_commands"]);
    expect(
      (
        await createHostTerminal(noPalette.client, {
          cwd: "/repo",
          defaultColors: { foreground: "#111111", background: "#ffffff" },
        })
      ).error,
    ).toMatch(/colors/i);
    expect(noPalette.calls).toEqual([]);
  });

  it("retries a rejected creation without an extra lookup", async () => {
    let attempt = 0;
    const host = createHost({
      "terminal.session.create": () => {
        if (++attempt === 1) return { terminal: null, error: "outside workspace", requestId: "r" };
        return {
          terminal: { id: terminal.id, cwd: "/repo" },
          createdTerminal: terminal,
          error: null,
          requestId: "r",
        };
      },
    });
    expect((await createHostTerminal(host.client, { cwd: "/bad" })).error).toBe(
      "outside workspace",
    );
    expect((await createHostTerminal(host.client, { cwd: "/repo" })).terminal?.id).toBe("t1");
    expect(host.calls.map((c) => c.method)).toEqual([
      "terminal.session.create",
      "terminal.session.create",
    ]);
  });

  it("uses a given workspace id and reports a refused spawn as an error", async () => {
    const host = createHost({
      "terminal.session.create": () => {
        return { terminal: null, error: "spawn failed", requestId: "r" };
      },
    });
    const created = await createHostTerminal(host.client, { cwd: "/elsewhere", workspaceId: "w9" });
    expect(host.callsTo("workspace.list")).toEqual([]);
    expect(host.callsTo("terminal.session.create")).toEqual([
      { workspaceId: "w9", cwd: "/elsewhere", requestId: "r" },
    ]);
    expect(created).toMatchObject({ terminal: null, error: "spawn failed" });
  });

  it("rejects a terminal create when the host disconnects", async () => {
    const host = createHost({
      "terminal.session.create": () => {
        throw new DaemonConnectionError("offline");
      },
    });
    await expect(createHostTerminal(host.client, { cwd: "/repo" })).rejects.toMatchObject({
      code: "DAEMON_CONNECTION_LOST",
    });
  });

  it("shares the stable client ID between initial colors, palette and resize", async () => {
    const host = createHost({
      "terminal.session.create": () => ({
        terminal: { id: terminal.id, cwd: "/repo" },
        createdTerminal: terminal,
        requestId: "create-1",
        error: null,
      }),
      "terminal.palette": () => null,
      "terminal.resize": () => null,
    });
    const colors = { foreground: "#111111", background: "#ffffff" };
    await host.client.createTerminal("/repo", undefined, "create-1", { defaultColors: colors });
    sendHostTerminalInput(host.client, "t1", { type: "palette", defaultColors: colors });
    sendHostTerminalInput(host.client, "t1", { type: "resize", rows: 25, cols: 90 });
    await vi.waitFor(() => expect(host.callsTo("terminal.resize")).toHaveLength(1));

    const create = host.callsTo("terminal.session.create")[0];
    const palette = host.callsTo("terminal.palette")[0];
    const resize = host.callsTo("terminal.resize")[0];
    expect(create).toMatchObject({ requestId: "r", cwd: "/repo", defaultColors: colors });
    expect(typeof create.client).toBe("string");
    expect(palette).toMatchObject({ id: "t1", defaultColors: colors, intent: "claim" });
    expect(palette.client).toBe(create.client);
    expect(resize.client).toBe(create.client);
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
    const host = createHost({
      "terminal.session.close": () => ({ terminalId: "t1", success: true, requestId: "r" }),
    });
    expect(await killHostTerminal(host.client, "t1")).toMatchObject({
      terminalId: "t1",
      success: true,
    });
    expect(host.callsTo("terminal.session.close")).toEqual([{ terminalId: "t1", requestId: "r" }]);
  });

  it("returns a close refusal without inventing success", async () => {
    const host = createHost({
      "terminal.session.close": () => ({ terminalId: "t1", success: false, requestId: "r" }),
    });
    await expect(killHostTerminal(host.client, "t1")).resolves.toEqual({
      terminalId: "t1",
      success: false,
      requestId: "r",
    });
    expect(host.callsTo("terminal.session.close")).toEqual([{ terminalId: "t1", requestId: "r" }]);
  });

  it("rejects close if the host lacks terminal session commands", async () => {
    const host = createHost({}, ["terminal_create_cwd"]);
    await expect(killHostTerminal(host.client, "t1")).rejects.toThrow(/update/i);
    expect(host.calls).toEqual([]);
  });
});

describe("renameHostTerminal", () => {
  it("sends the shared title and reports a refusal", async () => {
    const host = createHost({
      "terminal.session.rename": () => ({ requestId: "r", success: true, error: null }),
    });
    expect(
      await renameHostTerminal(host.client, { terminalId: "t1", title: "  logs " }),
    ).toMatchObject({ success: true, error: null });
    expect(host.callsTo("terminal.session.rename")).toEqual([
      { terminalId: "t1", title: "  logs ", requestId: "r" },
    ]);

    const refusing = createHost({
      "terminal.session.rename": () => ({
        requestId: "r",
        success: false,
        error: "title is empty",
      }),
    });
    expect(
      await renameHostTerminal(refusing.client, { terminalId: "t1", title: " " }),
    ).toMatchObject({ success: false, error: "title is empty" });
  });

  it("returns an update error without calling an older host", async () => {
    const host = createHost({}, ["terminal_create_cwd"]);
    expect(
      await renameHostTerminal(host.client, { terminalId: "t1", title: "logs" }),
    ).toMatchObject({
      success: false,
      error: expect.stringMatching(/update/i),
    });
    expect(host.calls).toEqual([]);
  });
});
