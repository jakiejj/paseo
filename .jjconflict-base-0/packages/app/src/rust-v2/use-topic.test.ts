// @vitest-environment jsdom

import { cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { z } from "zod";
import { collectionTopic } from "@/subscriptions/collection";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => `cluster/${serverId}`,
}));

import { useRustTopic } from "./use-topic";

const items = collectionTopic("use-topic-items", z.object({ id: z.string() }));

function createSource() {
  const opened: TopicHandlers[] = [];
  const source: TopicSource = {
    subscribe(_topic, _params, handlers) {
      opened.push(handlers);
      return { close: () => {} };
    },
    call: () => Promise.resolve(null),
  };
  return { source, opened };
}

describe("useRustTopic", () => {
  afterEach(() => {
    cleanup();
  });

  it("reads the entry the agent feed holds for a cluster member", () => {
    const { source, opened } = createSource();
    // The agent feed keys the member's source and entries by subscriptionHostKey.
    subscriptions.setSource("cluster/srv", source);
    const release = subscriptions.acquire("cluster/srv", items, {});
    opened[0]?.snapshot([{ id: "a" }], { resumed: false });

    const { result } = renderHook(() => useRustTopic("srv", source, items, {}));

    expect(result.current.status).toBe("live");
    expect(opened).toHaveLength(1);
    release();
    subscriptions.setSource("cluster/srv", null);
  });
});
