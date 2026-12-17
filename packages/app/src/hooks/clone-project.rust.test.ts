import { createClientCommands, cloneUrl } from "../../../../rust/app-adapter/src/client-commands";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { cloneProject, type CloneProjectProgress } from "./clone-project";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => serverId,
}));

interface OpenSub {
  topic: string;
  params: unknown;
  handlers: TopicHandlers;
  closed: boolean;
}

function fakeHost(answer: (params: Record<string, unknown>, subs: OpenSub[]) => unknown) {
  const subs: OpenSub[] = [];
  const calls: { method: string; params: unknown; timeoutMs?: number }[] = [];
  const source: TopicSource = {
    subscribe(topic, params, handlers) {
      const sub: OpenSub = { topic, params, handlers, closed: false };
      subs.push(sub);
      // The daemon answers a `clone` subscription with `pending` until the call starts git.
      queueMicrotask(() => handlers.snapshot({ state: "pending" }, { resumed: false }));
      return { close: () => (sub.closed = true) };
    },
    async call(method, params, options) {
      calls.push({ method, params, timeoutMs: options?.timeoutMs });
      return answer(params as Record<string, unknown>, subs);
    },
  };
  const client = {
    rustTopicSource: () => source,
    ...createClientCommands(
      () => source,
      (given) => given ?? "r",
    ),
  };
  return { client, subs, calls };
}

function openClone(subs: OpenSub[]): OpenSub {
  const sub = subs.find((s) => s.topic === "clone" && !s.closed);
  if (!sub) throw new Error("no open clone subscription");
  return sub;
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
      expect(sub.params).toEqual({ clone_id: params.clone_id });
      sub.handlers.delta({ state: "running", phase: "Receiving objects", percent: 40 });
      sub.handlers.delta({ state: "running", phase: "Resolving deltas", current: 1, total: 4 });
      return {
        project: { id: "p3", path: "/srv/repo", name: "repo", git: true, created_at: 1 },
        workspace: {},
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
    expect(call.method).toBe("project.clone");
    expect(call.params).toMatchObject({ url: "git@github.com:acme/repo.git", dir: "~/dev/repo" });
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
      url: "https://github.com/acme/repo.git",
      dir: "/srv/repo",
    });
    expect(fake.subs.every((s) => s.closed)).toBe(true);
  });

  it("preserves the project root identity and trims a trailing Windows separator", async () => {
    const fake = fakeHost(() => ({
      project: { id: "p1", path: "C:/work/repo", root_commit: "abc", jj: { colocated: true } },
    }));
    hosts.push("clone-host-3");
    const result = await cloneProject({
      client: fake.client,
      serverId: "clone-host-3",
      repo: "org/repo",
      targetDirectory: "C:/work\\",
    });
    expect(result.project?.projectKey).toBe("root:abc");
    expect(fake.calls[0].params).toMatchObject({ dir: "C:/work/repo" });
  });

  it("turns owner/repo into a GitHub URL", () => {
    expect(cloneUrl("acme/repo", undefined)).toBe("https://github.com/acme/repo.git");
    expect(cloneUrl("acme/repo.git", "ssh")).toBe("git@github.com:acme/repo.git");
    expect(cloneUrl("git@host:x/y.git", "https")).toBe("git@host:x/y.git");
  });
});
