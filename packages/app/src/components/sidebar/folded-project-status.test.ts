import { describe, expect, it } from "vitest";
import { foldedHeaderIndicator, latestActiveWorkspace } from "./folded-project-status";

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

describe("foldedHeaderIndicator", () => {
  it("shows the row's badge when the latest workspace is active", () => {
    expect(
      foldedHeaderIndicator(true, { statusBucket: "running", statusEnteredAt: at(1) }),
    ).toEqual({
      kind: "badge",
      bucket: "running",
    });
    expect(
      foldedHeaderIndicator(true, { statusBucket: "needs_input", statusEnteredAt: at(1) }),
    ).toEqual({ kind: "badge", bucket: "needs_input" });
  });

  it("shows the idle dot with its activity time when the latest workspace is idle", () => {
    const when = at(45);
    expect(foldedHeaderIndicator(true, { statusBucket: "done", statusEnteredAt: when })).toEqual({
      kind: "idle",
      activityAt: when,
    });
  });

  it("is never blank while folded, even with no workspaces or no activity", () => {
    expect(foldedHeaderIndicator(true, null)).toEqual({ kind: "idle", activityAt: null });
    expect(foldedHeaderIndicator(true, { statusBucket: "done", statusEnteredAt: null })).toEqual({
      kind: "idle",
      activityAt: null,
    });
  });

  it("shows nothing while the project is expanded", () => {
    expect(
      foldedHeaderIndicator(false, { statusBucket: "running", statusEnteredAt: at(1) }),
    ).toBeNull();
  });
});
