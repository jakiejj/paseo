import { describe, expect, it } from "vitest";
import { headerIndicator, latestActiveWorkspace } from "./folded-project-status";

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
