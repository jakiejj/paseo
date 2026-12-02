import { describe, expect, it } from "vitest";
import type { TopicSource } from "@/subscriptions/source";
import { readHostProjectConfig, writeHostProjectConfig } from "./operations.rust";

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

function adapterOnly(): Promise<never> {
  return Promise.reject(new Error("the adapter no longer serves project config"));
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
      if (!handler) throw new RpcError("not_found", `no method ${method}`);
      return handler(record);
    },
  };
  const client = {
    rustTopicSource: () => source,
    readProjectConfig: adapterOnly,
    writeProjectConfig: adapterOnly,
  };
  const callsTo = (method: string) =>
    calls.filter((call) => call.method === method).map((call) => call.params);
  return { client, callsTo };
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

    expect(await readHostProjectConfig(host.client, "/repo")).toMatchObject({
      ok: true,
      config: null,
      revision: null,
    });

    file = { text: '[mcp.db]\ncommand = "db"\n\n[scripts]\ndev = "npm run dev"\n', mtime: 1000 };
    expect(await readHostProjectConfig(host.client, "/repo")).toMatchObject({
      ok: true,
      config: {
        worktree: { setup: [], teardown: [] },
        scripts: { dev: { command: "npm run dev" } },
      },
      revision: { mtimeMs: 1000 },
    });

    const written = await writeHostProjectConfig(host.client, {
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

    const stale = await writeHostProjectConfig(host.client, {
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
    await writeHostProjectConfig(host.client, {
      repoRoot: "/repo",
      config: {},
      expectedRevision: null,
    });
    expect(host.callsTo("file.write")[0]).toMatchObject({ overwrite: false });
    expect(host.callsTo("file.write")[0]).not.toHaveProperty("if_mtime");
  });

  it("reports a repo outside every workspace as project_not_found", async () => {
    const host = createHost();
    expect(await readHostProjectConfig(host.client, "/nowhere")).toMatchObject({
      ok: false,
      error: { code: "project_not_found" },
    });
  });
});
