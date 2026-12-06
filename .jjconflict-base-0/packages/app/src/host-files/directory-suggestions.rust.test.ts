import { describe, expect, it } from "vitest";
import type { TopicSource } from "@/subscriptions/source";
import { getHostDirectorySuggestions } from "./directory-suggestions.rust";

type Params = Record<string, unknown>;
type Handler = (params: Params) => unknown;

function adapterOnly(): Promise<never> {
  return Promise.reject(new Error("the adapter no longer serves suggestions"));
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
  const client = { rustTopicSource: () => source, getDirectorySuggestions: adapterOnly };
  const callsTo = (method: string) =>
    calls.filter((call) => call.method === method).map((call) => call.params);
  return { client, callsTo };
}

describe("getHostDirectorySuggestions", () => {
  it("searches the workspace's files with the caller's limit", async () => {
    const host = createHost({ "file.search": () => ["src/app.ts", "src/main.ts"] });
    const result = await getHostDirectorySuggestions(host.client, {
      query: "app",
      cwd: "/repo",
      limit: 5,
    });
    expect(host.callsTo("file.search")).toEqual([{ workspace_id: "w1", query: "app", limit: 5 }]);
    expect(result).toMatchObject({
      error: null,
      directories: [],
      entries: [
        { path: "src/app.ts", kind: "file" },
        { path: "src/main.ts", kind: "file" },
      ],
    });
  });

  it("keeps paths under a subdirectory cwd, relative to it", async () => {
    const host = createHost({
      "file.search": () => ["src/app.ts", "docs/app.md", "src/lib/app.ts"],
    });
    const result = await getHostDirectorySuggestions(host.client, {
      query: "app",
      cwd: "/repo/src",
      limit: 1,
    });
    expect(host.callsTo("file.search")[0]).toMatchObject({ limit: 1000 });
    expect(result.entries).toEqual([{ path: "app.ts", kind: "file" }]);
  });

  it("keeps only paths ending with the query in suffix mode", async () => {
    const host = createHost({
      "file.search": () => ["src/app.ts", "src/happ.ts", "lib/src/app.ts"],
    });
    const result = await getHostDirectorySuggestions(host.client, {
      query: "./src/app.ts",
      cwd: "/repo",
      matchMode: "suffix",
    });
    expect(result.entries.map((entry) => entry.path)).toEqual(["src/app.ts", "lib/src/app.ts"]);
  });

  it("returns nothing inside a workspace when files are excluded", async () => {
    const host = createHost();
    const result = await getHostDirectorySuggestions(host.client, {
      query: "app",
      cwd: "/repo",
      includeFiles: false,
    });
    expect(result.entries).toEqual([]);
    expect(host.callsTo("file.search")).toEqual([]);
  });

  it("suggests host directories without a cwd, capped at the daemon's limit", async () => {
    const host = createHost({ "fs.suggest": () => [{ path: "/home/me/code" }] });
    const result = await getHostDirectorySuggestions(host.client, { query: "~/co", limit: 500 });
    expect(host.callsTo("fs.suggest")).toEqual([{ query: "~/co", limit: 100 }]);
    expect(result).toMatchObject({
      directories: ["/home/me/code"],
      entries: [{ path: "/home/me/code", kind: "directory" }],
    });
  });

  it("reports a failed call as an error", async () => {
    const host = createHost({
      "fs.suggest": () => {
        throw new Error("denied");
      },
    });
    expect(await getHostDirectorySuggestions(host.client, { query: "/" })).toMatchObject({
      entries: [],
      error: "denied",
    });
  });
});
