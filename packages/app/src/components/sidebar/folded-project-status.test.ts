import { describe, expect, it } from "vitest";
import {
  headerIndicator,
  headerIndicatorShownWhen,
  headerIndicatorsByKey,
  latestActiveWorkspace,
} from "./folded-project-status";

const T = Date.parse("2026-12-05T10:00:00.000Z");
const at = (minutesAgo: number) => new Date(T - minutesAgo * 60_000);

describe("latestActiveWorkspace", () => {
  it("picks the most recent activity, whatever its bucket", () => {
    const latest = latestActiveWorkspace([
      { statusBucket: "needs_input", statusEnteredAt: at(90) },
      { statusBucket: "done", statusEnteredAt: at(2) },
      { statusBucket: "running", statusEnteredAt: at(30) },
    ]);
    expect(latest?.statusBucket).toBe("done");
  });

  it("keeps the earlier workspace on a tie and returns null for none", () => {
    const first = { statusBucket: "running" as const, statusEnteredAt: at(5) };
    const second = { statusBucket: "done" as const, statusEnteredAt: at(5) };
    expect(latestActiveWorkspace([first, second])).toBe(first);
    expect(latestActiveWorkspace([])).toBeNull();
  });

  it("ranks a workspace with no activity time last", () => {
    const dated = { statusBucket: "done" as const, statusEnteredAt: at(60) };
    const undated = { statusBucket: "running" as const, statusEnteredAt: null };
    expect(latestActiveWorkspace([undated, dated])).toBe(dated);
  });
});

describe("headerIndicator", () => {
  it("shows the row's badge when the latest workspace is active", () => {
    expect(headerIndicator({ statusBucket: "running", statusEnteredAt: at(1) })).toEqual({
      kind: "badge",
      bucket: "running",
    });
    expect(headerIndicator({ statusBucket: "needs_input", statusEnteredAt: at(1) })).toEqual({
      kind: "badge",
      bucket: "needs_input",
    });
  });

  it("shows the idle dot with its activity time when the latest workspace is idle", () => {
    const when = at(45);
    expect(headerIndicator({ statusBucket: "done", statusEnteredAt: when })).toEqual({
      kind: "idle",
      activityAt: when,
    });
  });

  it("is never blank, with no workspaces or no activity", () => {
    expect(headerIndicator(null)).toEqual({ kind: "idle", activityAt: null });
    expect(headerIndicator({ statusBucket: "done", statusEnteredAt: null })).toEqual({
      kind: "idle",
      activityAt: null,
    });
  });
});

describe("headerIndicator with the latest workspace's host", () => {
  const running = { statusBucket: "running" as const, statusEnteredAt: at(1) };
  const done = { statusBucket: "done" as const, statusEnteredAt: at(120) };

  it("never claims running or idle for a workspace on an offline host", () => {
    expect(headerIndicator(running, "offline")).toEqual({ kind: "host", status: "offline" });
    expect(headerIndicator(done, "offline")).toEqual({ kind: "host", status: "offline" });
  });

  it("shows connecting while the latest workspace's host is connecting", () => {
    expect(headerIndicator(running, "connecting")).toEqual({ kind: "host", status: "connecting" });
  });

  it("maps idle and error hosts to offline, as the host dot does", () => {
    expect(headerIndicator(done, "idle")).toEqual({ kind: "host", status: "offline" });
    expect(headerIndicator(done, "error")).toEqual({ kind: "host", status: "offline" });
  });

  it("keeps the badge or idle dot while the host is online", () => {
    expect(headerIndicator(running, "online")).toEqual({ kind: "badge", bucket: "running" });
    expect(headerIndicator(done, "online")).toEqual({
      kind: "idle",
      activityAt: done.statusEnteredAt,
    });
  });

  it("has no host to speak for a project with no workspaces", () => {
    expect(headerIndicator(null, "offline")).toEqual({ kind: "idle", activityAt: null });
  });
});

describe("headerIndicatorShownWhen", () => {
  const idle = { kind: "idle" as const, activityAt: null };
  const host = { kind: "host" as const, status: "offline" as const };

  it("shows the folded indicator only while folded", () => {
    expect(headerIndicatorShownWhen(idle, true)).toEqual(idle);
    expect(headerIndicatorShownWhen(idle, false)).toBeNull();
  });

  it("shows no header status on an expanded header, offline host included", () => {
    expect(headerIndicatorShownWhen(host, false)).toBeNull();
    expect(headerIndicatorShownWhen(idle, false)).toBeNull();
    expect(headerIndicatorShownWhen({ kind: "badge", bucket: "running" }, false)).toBeNull();
  });

  it("shows nothing for a project with no indicator", () => {
    expect(headerIndicatorShownWhen(undefined, true)).toBeNull();
  });
});

describe("headerIndicatorsByKey", () => {
  // The same project in two sections: each header reads only the workspaces its section lists.
  const running = { statusBucket: "running" as const, statusEnteredAt: at(1), serverId: "h" };
  const idle = { statusBucket: "done" as const, statusEnteredAt: at(120), serverId: "h" };
  const hostsOnline = new Map([["h", "online" as const]]);

  it("shows a project's running workspace only in the section that lists it", () => {
    const inRecent = headerIndicatorsByKey([{ key: "alpha", workspaces: [running] }], hostsOnline);
    const inShowMore = headerIndicatorsByKey([{ key: "alpha", workspaces: [idle] }], hostsOnline);
    expect(inRecent.get("alpha")).toEqual({ kind: "badge", bucket: "running" });
    expect(inShowMore.get("alpha")).toEqual({ kind: "idle", activityAt: idle.statusEnteredAt });
  });

  it("a group with no workspaces in this section shows the idle dot", () => {
    const map = headerIndicatorsByKey([{ key: "alpha", workspaces: [] }], hostsOnline);
    expect(map.get("alpha")).toEqual({ kind: "idle", activityAt: null });
  });
});
