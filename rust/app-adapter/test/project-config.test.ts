import { describe, expect, it } from "vitest";
import type { RustTopicSource } from "../src/daemon-client";
import { readProjectConfig, writeProjectConfig } from "../src/project-config";

class RpcError extends Error {
  constructor(
    readonly code: string,
    message: string,
    readonly data?: unknown,
  ) {
    super(message);
  }
}

type Params = Record<string, unknown>;
type Handler = (params: Params) => unknown;

function createHost(methods: Record<string, Handler> = {}) {
  const calls: Array<{ method: string; params: Params }> = [];
  const handlers: Record<string, Handler> = {
    "workspace.list": () => [{ id: "w1", path: "/repo", archived: false }],
    ...methods,
  };
  const source: Pick<RustTopicSource, "call"> = {
    async call(method, params) {
      const record: Params = typeof params === "object" && params !== null ? { ...params } : {};
      calls.push({ method, params: record });
      const handler = handlers[method];
      if (!handler) throw new RpcError("not_found", `no method ${method}`);
      return handler(record);
    },
  };
  const callsTo = (method: string) =>
    calls.filter((call) => call.method === method).map((call) => call.params);
  return { source, callsTo };
}

describe("project config", () => {
  it("reads and writes .paseo/config.toml, keeping sections the app has no field for", async () => {
    let file: { text: string; mtime: number } | null = null;
    const host = createHost({
      "file.read": (p) => {
        expect(p).toEqual({ workspace_id: "w1", path: ".paseo/config.toml" });
        if (!file) throw new RpcError("not_found", "no file");
        return { text: file.text, size: file.text.length, binary: false, mtime: file.mtime };
      },
      "file.write": (p) => {
        if (p.if_mtime !== undefined && p.if_mtime !== file?.mtime) {
          throw new RpcError("conflict", "changed", { mtime: file?.mtime ?? 0, size: 1 });
        }
        file = { text: String(p.text), mtime: (file?.mtime ?? 0) + 1000 };
        return { path: p.path, size: file.text.length };
      },
    });

    expect(await readProjectConfig(host.source, "r", "/repo")).toMatchObject({
      ok: true,
      config: null,
      revision: null,
    });

    file = { text: '[mcp.db]\ncommand = "db"\n\n[scripts]\ndev = "npm run dev"\n', mtime: 1000 };
    expect(await readProjectConfig(host.source, "r", "/repo")).toMatchObject({
      ok: true,
      config: {
        worktree: { setup: [], teardown: [] },
        scripts: { dev: { command: "npm run dev" } },
      },
      revision: { mtimeMs: 1000 },
    });

    const written = await writeProjectConfig(host.source, "r", {
      repoRoot: "/repo",
      config: {
        worktree: { setup: ["npm ci"] },
        scripts: { dev: { command: "npm run dev", type: "service", port: 3000 } },
      },
      expectedRevision: { mtimeMs: 1000, size: 0 },
    });
    expect(written).toMatchObject({
      ok: true,
      config: { worktree: { setup: ["npm ci"] }, scripts: { dev: { command: "npm run dev" } } },
      revision: { mtimeMs: 2000 },
    });
    expect(host.callsTo("file.write")[0]).toMatchObject({ if_mtime: 1000 });
    expect(file!.text).toContain("[mcp.db]");

    const stale = await writeProjectConfig(host.source, "r", {
      repoRoot: "/repo",
      config: {},
      expectedRevision: { mtimeMs: 1000, size: 0 },
    });
    expect(stale).toMatchObject({
      ok: false,
      error: { code: "stale_project_config", currentRevision: { mtimeMs: 2000 } },
    });
  });

  it("creates the file only when none exists without a revision", async () => {
    const host = createHost({
      "file.read": () => {
        throw new RpcError("not_found", "no file");
      },
      "file.write": () => ({ path: ".paseo/config.toml", size: 1 }),
    });
    await writeProjectConfig(host.source, "r", {
      repoRoot: "/repo",
      config: {},
      expectedRevision: null,
    });
    expect(host.callsTo("file.write")[0]).toMatchObject({ overwrite: false });
    expect(host.callsTo("file.write")[0]).not.toHaveProperty("if_mtime");
  });

  it("reports a repo outside every workspace as project_not_found", async () => {
    const host = createHost();
    expect(await readProjectConfig(host.source, "r", "/nowhere")).toMatchObject({
      ok: false,
      error: { code: "project_not_found" },
    });
  });
});
