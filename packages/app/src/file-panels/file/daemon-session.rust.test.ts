import { afterEach, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { createDaemonFileSession } from "./daemon-session.rust";
import { FileHandle, type FileObservation } from "./handle";
import { PluginFileConflictError } from "@getpaseo/plugin/client";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => `key:${serverId}`,
}));

interface OpenSub {
  topic: string;
  params: unknown;
  handlers: TopicHandlers;
  closed: boolean;
}

class RpcError extends Error {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
}

const HOST = "key:srv";

afterEach(() => {
  subscriptions.setSource(HOST, null);
});

function createHost() {
  const subs: OpenSub[] = [];
  const source: TopicSource = {
    subscribe(topic, params, handlers) {
      const sub: OpenSub = { topic, params, handlers, closed: false };
      subs.push(sub);
      return { close: () => (sub.closed = true) };
    },
    async call(method) {
      throw new RpcError("not_found", method);
    },
  };
  subscriptions.setSource(HOST, source);
  const client = {
    rustTopicSource: () => source,
    readFile: adapterOnly,
    subscribeFile: adapterOnly,
    writeFile: adapterOnly,
  };
  return { subs, client, open: () => subs.find((sub) => sub.topic === "fs.file" && !sub.closed) };
}

function adapterOnly(): Promise<never> {
  return Promise.reject(new Error("the adapter no longer serves files"));
}

function session(client: ReturnType<typeof createHost>["client"]) {
  return createDaemonFileSession(
    client,
    { workspaceFileEditing: true, fileByteWrites: true },
    { serverId: "srv" },
  );
}

it("requires native file targets before opening a subscription", async () => {
  const host = createHost();
  const files = createDaemonFileSession(
    host.client,
    { workspaceFileEditing: false, fileByteWrites: false },
    { serverId: "srv" },
  );
  await expect(files.observe({ cwd: "/repo", path: "a.ts" }, () => {})).rejects.toThrow(
    "Update the host",
  );
  expect(host.subs).toHaveLength(0);
});

it("follows the file's fs.file topic and reports its deletion as missing", async () => {
  const host = createHost();
  const observed: FileObservation[] = [];
  const pending = session(host.client).observe({ cwd: "/repo", path: "src/a.ts" }, (next) =>
    observed.push(next),
  );
  await vi.waitFor(() => expect(host.open()).toBeDefined());
  const sub = host.open()!;
  expect(sub.params).toEqual({ cwd: "/repo", path: "src/a.ts" });
  sub.handlers.snapshot(
    { text: "one", size: 3, binary: false, mtime: 86_400_000 },
    {
      resumed: false,
    },
  );
  const { initial, unsubscribe } = await pending;
  expect(initial).toEqual({
    status: "ready",
    size: 3,
    modifiedAt: "1970-01-02T00:00:00.000Z",
    kind: "text",
    mimeType: "text/plain",
  });

  sub.handlers.delta({ text: "two!", size: 4, binary: false, mtime: 86_401_000 });
  expect(observed).toEqual([expect.objectContaining({ status: "ready", size: 4 })]);

  sub.closed = true;
  sub.handlers.closed(new RpcError("not_found", "deleted"));
  expect(observed[1]).toEqual({ status: "missing", cwd: "/repo", path: "src/a.ts" });

  // The store reopens a closed subscription, so a recreated file comes back.
  await vi.waitFor(() => expect(host.open()).toBeDefined());
  host.open()!.handlers.snapshot(
    { text: "new", size: 3, binary: false, mtime: 86_402_000 },
    {
      resumed: false,
    },
  );
  expect(observed[2]).toMatchObject({ status: "ready", modifiedAt: "1970-01-02T00:00:02.000Z" });

  unsubscribe();
  expect(host.open()).toBeUndefined();
});

it("classifies binary files by extension", async () => {
  const host = createHost();
  const pending = session(host.client).observe({ cwd: "/repo", path: "logo.png" }, () => {});
  await vi.waitFor(() => expect(host.open()).toBeDefined());
  host.open()!.handlers.snapshot(
    { base64: "", size: 0, binary: true, mtime: 0 },
    {
      resumed: false,
    },
  );
  const { initial, unsubscribe } = await pending;
  expect(initial).toMatchObject({ status: "ready", kind: "image", mimeType: "image/png" });
  unsubscribe();
});

it("shares a file across panels and preserves the original write base through reconnect", async () => {
  const host = createHost();
  const target = { cwd: "/repo", path: "a.ts" };
  const version = {
    status: "ready" as const,
    ...target,
    size: 4,
    modifiedAt: new Date(20).toISOString(),
  };
  const writeFile = vi.fn(async () => ({ status: "conflict" as const, version }));
  const files = createDaemonFileSession(
    { ...host.client, writeFile },
    { workspaceFileEditing: true, fileByteWrites: true },
    { serverId: "srv" },
  );
  const panels = [0, 1].map(() => new FileHandle(files, target, "/repo/a.ts"));
  for (const panel of panels) panel.setObserving(true);
  const sub = host.open()!;
  expect(host.subs).toHaveLength(1);
  sub.handlers.snapshot({ text: "one", binary: false, size: 3, mtime: 10 }, { resumed: false });
  await vi.waitFor(() => expect(panels[1].file.size).toBe(3));
  sub.handlers.interrupted?.(new Error("offline"));
  sub.handlers.snapshot({ text: "two!", binary: false, size: 4, mtime: 20 }, { resumed: false });
  expect(panels.map((panel) => panel.file.size)).toEqual([4, 4]);
  await expect(panels[0].file.writeText("my draft")).rejects.toBeInstanceOf(
    PluginFileConflictError,
  );
  expect(writeFile).toHaveBeenCalledWith(
    expect.objectContaining({
      content: "my draft",
      expectedModifiedAt: new Date(10).toISOString(),
    }),
  );
  panels[0].dispose();
  expect(sub.closed).toBe(false);
  panels[1].dispose();
  expect(sub.closed).toBe(true);
});

it("reports access denied separately from deletion even with a cached value", async () => {
  const host = createHost();
  const seen: FileObservation[] = [];
  const pending = session(host.client).observe({ cwd: "/repo", path: "private" }, (next) =>
    seen.push(next),
  );
  const sub = host.open()!;
  sub.handlers.snapshot({ text: "one", binary: false, size: 3, mtime: 10 }, { resumed: false });
  const handle = await pending;
  sub.handlers.closed(new RpcError("forbidden", "denied"));
  expect(seen).toEqual([expect.objectContaining({ status: "error", error: "denied" })]);
  handle.unsubscribe();
});
