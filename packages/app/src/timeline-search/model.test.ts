import { describe, expect, it } from "vitest";
import {
  mergeTimelineSearchHits,
  parseSnippet,
  toTimelineSearchHit,
  type TimelineSearchHostRef,
  type WireTimelineSearchHit,
} from "./model";

function wire(overrides: Partial<WireTimelineSearchHit> = {}): WireTimelineSearchHit {
  return {
    agent_id: "a1",
    workspace_id: "w1",
    title: "Fix the build",
    archived: false,
    item_id: "i1",
    index: 3,
    kind: "assistant_message",
    rev: 7,
    snippet: "the [build] passes",
    score: 2,
    created_at: Date.UTC(2026, 10, 30, 12),
    ...overrides,
  };
}

const laptop: TimelineSearchHostRef = {
  serverId: "laptop",
  hostLabel: "Laptop",
  clusterName: null,
};
const server: TimelineSearchHostRef = {
  serverId: "server",
  hostLabel: "Server",
  clusterName: "Home",
};

describe("parseSnippet", () => {
  it("drops the markers and marks what they wrapped", () => {
    expect(parseSnippet("…run [cargo] [test] now")).toEqual({
      text: "…run cargo test now",
      ranges: [
        { start: 5, length: 5 },
        { start: 11, length: 4 },
      ],
    });
  });

  it("collapses line breaks to one space and keeps the marks on their words", () => {
    const parsed = parseSnippet("first line\n\n  [second] line ");
    expect(parsed.text).toBe("first line second line");
    expect(parsed.ranges).toEqual([{ start: 11, length: 6 }]);
    const [range] = parsed.ranges;
    expect(parsed.text.slice(range.start, range.start + range.length)).toBe("second");
  });

  it("keeps an unclosed bracket as text", () => {
    expect(parseSnippet("open [ only")).toEqual({ text: "open [ only", ranges: [] });
  });
});

describe("toTimelineSearchHit", () => {
  it("names the host and cluster and keys the hit across hosts", () => {
    const hit = toTimelineSearchHit(server, wire({ kind: "user_message" }));
    expect(hit).toMatchObject({
      id: "server:a1:i1",
      serverId: "server",
      hostLabel: "Server",
      clusterName: "Home",
      agentTitle: "Fix the build",
      kind: "user",
      text: "the build passes",
      ranges: [{ start: 4, length: 5 }],
    });
    expect(hit.createdAt.toISOString()).toBe("2026-11-30T12:00:00.000Z");
    expect(toTimelineSearchHit(laptop, wire({ kind: "tool_call" })).kind).toBe("tool");
  });
});

describe("mergeTimelineSearchHits", () => {
  it("orders hits from every host by score, then newest first, and cuts to the limit", () => {
    const fromLaptop = [
      toTimelineSearchHit(laptop, wire({ item_id: "l-best", score: 9 })),
      toTimelineSearchHit(laptop, wire({ item_id: "l-old", score: 3, created_at: 1_000 })),
    ];
    const fromServer = [
      toTimelineSearchHit(server, wire({ item_id: "s-mid", score: 5 })),
      toTimelineSearchHit(server, wire({ item_id: "s-new", score: 3, created_at: 2_000 })),
      toTimelineSearchHit(server, wire({ item_id: "s-worst", score: 1 })),
    ];
    expect(mergeTimelineSearchHits([fromLaptop, fromServer], 4).map((hit) => hit.id)).toEqual([
      "laptop:a1:l-best",
      "server:a1:s-mid",
      "server:a1:s-new",
      "laptop:a1:l-old",
    ]);
  });
});
