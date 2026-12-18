import { createClientCommands } from "../../../../rust/app-adapter/src/client-commands";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DaemonConnectionError } from "../../../../rust/app-adapter/src/errors";
import type { CommandSource } from "../../../../rust/app-adapter/src/client-commands";
import type { Methods } from "../../../../rust/client-ts/src/generated/api";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { cloneProject, type CloneProjectProgress } from "./clone-project";

// Vitest's manual mock resolver shares a call stack across simultaneous imports.
// Let both clones import host-key itself and isolate the stores it reads instead.
vi.mock("@/clusters/runtime", () => ({
  getClusterList: () => ({ getState: () => ({ clusters: [] }) }),
}));
vi.mock("@/runtime/host-runtime", () => ({
  getHostRuntimeStore: () => ({ getHosts: () => [] }),
}));

type Clone = Methods["project.clone.github"];

interface OpenSub {
  topic: string;
  params: { clone_id: string };
  handlers: TopicHandlers;
  closed: boolean;
}

function fakeHost(
  answer: (params: Clone["params"], subs: OpenSub[]) => Clone["result"] | Promise<Clone["result"]>,
  supported = true,
  progress: "pending" | "unavailable" | "silent" = "pending",
) {
  const subs: OpenSub[] = [];
  const calls: { method: string; params: Clone["params"]; timeoutMs?: number }[] = [];
  function call(
    method: string,
    params: unknown,
    options?: { timeoutMs?: number },
  ): Promise<unknown>;
  function call<M extends Parameters<CommandSource["call"]>[0]>(
    method: M,
    params: Methods[M]["params"],
    options?: { timeoutMs?: number },
  ): Promise<Methods[M]["result"]>;
  async function call(
    method: string,
    params: unknown,
    options?: { timeoutMs?: number },
  ): Promise<unknown> {
    if (method !== "project.clone.github") throw new Error(`unexpected command: ${method}`);
    const input = params as Clone["params"];
    calls.push({ method, params: input, timeoutMs: options?.timeoutMs });
    return answer(input, subs);
  }
  const source: TopicSource & CommandSource = {
    subscribe(topic, params, handlers) {
      const sub: OpenSub = { topic, params: params as OpenSub["params"], handlers, closed: false };
      subs.push(sub);
      queueMicrotask(() => {
        if (progress === "unavailable") {
          sub.closed = true;
          handlers.closed(new Error("progress unavailable"));
        } else if (progress === "pending")
          handlers.snapshot({ state: "pending" }, { resumed: false });
      });
      return { close: () => (sub.closed = true) };
    },
    call,
  };
  const client = {
    rustTopicSource: () => source,
    ...createClientCommands(
      () => source,
      (given) => given ?? "r",
      () => supported,
    ),
  };
  return { client, subs, calls };
}

function openClone(subs: OpenSub[]): OpenSub {
  const sub = subs.find((s) => s.topic === "clone" && !s.closed);
  if (!sub) throw new Error("no open clone subscription");
  return sub;
}

function successfulCloneResponse(params: Clone["params"]): Clone["result"] {
  const name = params.repo.split("/").at(-1) ?? params.repo;
  const checkoutPath = `/work/${name}`;
  return {
    requestId: params.requestId,
    repo: params.repo,
    checkoutPath,
    project: {
      projectId: name,
      projectKey: name,
      projectDisplayName: name,
      projectRootPath: checkoutPath,
      projectKind: "git",
    },
    error: null,
  };
}

function cloneStream(fake: ReturnType<typeof fakeHost>, repo: string) {
  const call = fake.calls.find((row) => row.params.repo === repo);
  const stream = fake.subs.find((row) => row.params.clone_id === call?.params.requestId);
  if (!stream) throw new Error(`missing clone stream for ${repo}`);
  return stream;
}

function holdClone(replies: Map<string, () => void>) {
  return (params: Clone["params"]) =>
    new Promise<Clone["result"]>((resolve) => {
      replies.set(params.repo, () => resolve(successfulCloneResponse(params)));
    });
}

const hosts: string[] = [];
afterEach(() => {
  for (const host of hosts.splice(0)) subscriptions.setSource(host, null);
});

describe("cloneProject (Rust)", () => {
  it("follows the clone topic and maps the cloned project", async () => {
    hosts.push("clone-host-1");
    const progress: CloneProjectProgress[] = [];
    const fake = fakeHost((params, subs) => {
      const sub = openClone(subs);
      expect(sub.params).toEqual({ clone_id: params.requestId });
      sub.handlers.delta({ state: "running", phase: "Receiving objects", percent: 40 });
      sub.handlers.delta({ state: "running", phase: "Resolving deltas", current: 1, total: 4 });
      return {
        project: {
          projectId: "p3",
          projectKey: "p3",
          projectRootPath: "/srv/repo",
          projectDisplayName: "repo",
          projectKind: "git",
        },
        requestId: params.requestId,
        checkoutPath: "/srv/repo",
        repo: "acme/repo",
        error: null,
      };
    });

    const result = await cloneProject({
      serverId: "clone-host-1",
      client: fake.client,
      repo: " acme/repo ",
      targetDirectory: "~/dev/",
      cloneProtocol: "ssh",
      onProgress: (p) => progress.push(p),
    });

    expect(result).toEqual({
      project: {
        projectId: "p3",
        projectKey: "p3",
        projectDisplayName: "repo",
        projectRootPath: "/srv/repo",
        projectKind: "git",
      },
      error: null,
    });
    const call = fake.calls[0];
    const cloneId = fake.subs[0].params.clone_id;
    expect(fake.calls).toHaveLength(1);
    expect(call.method).toBe("project.clone.github");
    expect(call.params).toMatchObject({
      requestId: cloneId,
      repo: " acme/repo ",
      targetDirectory: "~/dev/",
      cloneProtocol: "ssh",
    });
    expect(call.timeoutMs).toBe(5 * 60 * 1000);
    expect(progress).toEqual([
      { phase: null, fraction: null },
      { phase: "Receiving objects", fraction: 0.4 },
      { phase: "Resolving deltas", fraction: 0.25 },
    ]);
    expect(fake.subs.every((s) => s.closed)).toBe(true);
  });

  it("reports the call's error and releases the topic", async () => {
    hosts.push("clone-host-2");
    const fake = fakeHost(() => {
      throw new Error("target exists");
    });
    const result = await cloneProject({
      serverId: "clone-host-2",
      client: fake.client,
      repo: "https://github.com/acme/repo.git",
      targetDirectory: "/srv",
    });
    expect(result).toEqual({ project: null, error: "target exists" });
    expect(fake.calls[0].params).toMatchObject({
      repo: "https://github.com/acme/repo.git",
      targetDirectory: "/srv",
    });
    expect(fake.subs.every((s) => s.closed)).toBe(true);
  });

  it("rejects a clone interrupted by a host disconnect and releases its progress topic", async () => {
    hosts.push("clone-host-disconnect");
    const fake = fakeHost(() => {
      throw new DaemonConnectionError("offline");
    });
    await expect(
      cloneProject({
        serverId: "clone-host-disconnect",
        client: fake.client,
        repo: "org/repo",
        targetDirectory: "/work",
      }),
    ).rejects.toMatchObject({ code: "DAEMON_CONNECTION_LOST" });
    expect(fake.subs.every((sub) => sub.closed)).toBe(true);
  });

  it("starts the clone after the progress subscription times out and releases it afterward", async () => {
    hosts.push("clone-host-timeout");
    vi.useFakeTimers();
    try {
      const { client, subs, calls } = fakeHost(successfulCloneResponse, true, "silent");
      const pending = cloneProject({
        serverId: "clone-host-timeout",
        client,
        repo: "org/repo",
        targetDirectory: "/work",
      });
      for (let i = 0; i < 20 && subs.length === 0; i += 1) await Promise.resolve();
      expect(subs).toHaveLength(1);
      expect(calls).toHaveLength(0);
      await vi.advanceTimersByTimeAsync(2_000);

      await expect(pending).resolves.toMatchObject({ project: { projectId: "repo" }, error: null });
      expect(subs).toHaveLength(1);
      expect(subs[0]?.closed).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it("starts the clone when the host rejects the progress subscription", async () => {
    hosts.push("clone-host-unavailable");
    const fake = fakeHost(successfulCloneResponse, true, "unavailable");
    const result = await cloneProject({
      serverId: "clone-host-unavailable",
      client: fake.client,
      repo: "org/repo",
      targetDirectory: "/work",
    });

    expect(result).toMatchObject({ project: { projectId: "repo" }, error: null });
    expect(fake.calls).toHaveLength(1);
    expect(fake.subs).toHaveLength(1);
    expect(fake.subs[0]?.closed).toBe(true);
  });

  it("keeps concurrent clone IDs and progress streams independent", async () => {
    const serverId = "clone-host-concurrent";
    hosts.push(serverId);
    const progressA: CloneProjectProgress[] = [];
    const progressB: CloneProjectProgress[] = [];
    const replies = new Map<string, () => void>();
    const fake = fakeHost(holdClone(replies));
    const input = { client: fake.client, serverId, targetDirectory: "/work" };
    const a = cloneProject({
      ...input,
      repo: "org/a",
      onProgress: (value) => progressA.push(value),
    });
    const b = cloneProject({
      ...input,
      repo: "org/b",
      onProgress: (value) => progressB.push(value),
    });
    await vi.waitFor(() => expect(replies.size).toBe(2));
    expect(fake.calls).toHaveLength(2);
    expect(fake.subs).toHaveLength(2);
    const subA = cloneStream(fake, "org/a");
    const subB = cloneStream(fake, "org/b");
    expect(subA.params.clone_id).not.toBe(subB.params.clone_id);
    subB.handlers.delta({ state: "running", phase: "B", percent: 50 });
    replies.get("org/b")!();
    await expect(b).resolves.toMatchObject({ project: { projectId: "b" }, error: null });
    expect(subB.closed).toBe(true);
    expect(subA.closed).toBe(false);
    subA.handlers.delta({ state: "running", phase: "A", percent: 75 });
    replies.get("org/a")!();
    await expect(a).resolves.toMatchObject({ project: { projectId: "a" }, error: null });
    expect(progressA).toEqual([
      { phase: null, fraction: null },
      { phase: "A", fraction: 0.75 },
    ]);
    expect(progressB).toEqual([
      { phase: null, fraction: null },
      { phase: "B", fraction: 0.5 },
    ]);
    expect(subA.closed).toBe(true);
  });

  it("retains host identity on retry and opens a new progress stream", async () => {
    let attempt = 0;
    const fake = fakeHost((params, subs) => {
      expect(openClone(subs).params).toEqual({ clone_id: params.requestId });
      if (++attempt === 1) throw new Error("target exists");
      return {
        requestId: params.requestId,
        repo: "org/repo",
        checkoutPath: "/work/repo",
        error: null,
        project: {
          projectId: "p1",
          projectKey: "root:abc",
          projectDisplayName: "repo",
          projectRootPath: "/work/repo",
          projectKind: "git",
        },
      };
    });
    hosts.push("clone-host-3");
    const input = {
      client: fake.client,
      serverId: "clone-host-3",
      cloneProtocol: "https" as const,
      repo: "org/repo",
      targetDirectory: "/work",
    };
    expect((await cloneProject(input)).error).toBe("target exists");
    expect((await cloneProject(input)).project?.projectKey).toBe("root:abc");
    expect(fake.calls.map((c) => c.method)).toEqual([
      "project.clone.github",
      "project.clone.github",
    ]);
    expect(fake.subs[0].params).not.toEqual(fake.subs[1].params);
    expect(fake.subs.every((s) => s.closed)).toBe(true);
  });

  it("prompts an older host to update without attempting a clone", async () => {
    const fake = fakeHost(successfulCloneResponse, false);
    hosts.push("clone-host-4");
    const result = await cloneProject({
      client: fake.client,
      serverId: "clone-host-4",
      repo: "org/repo",
      targetDirectory: "/work",
    });
    expect(result.error).toMatch(/update/i);
    expect(fake.calls).toEqual([]);
    expect(fake.subs.every((s) => s.closed)).toBe(true);
  });
});
