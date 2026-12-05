import { describe, expect, it } from "vitest";
import { foldedHeaderIndicator, foldedProjectStatus } from "./folded-project-status";

const T = Date.parse("2026-12-05T10:00:00.000Z");
const at = (minutesAgo: number) => new Date(T - minutesAgo * 60_000);

describe("foldedProjectStatus", () => {
  it("shows the most urgent bucket, whatever is most recent", () => {
    expect(
      foldedProjectStatus([
        { statusBucket: "running", statusEnteredAt: at(1) },
        { statusBucket: "needs_input", statusEnteredAt: at(90) },
        { statusBucket: "done", statusEnteredAt: at(0) },
      ]),
    ).toBe("needs_input");
  });

  it("puts a running workspace above a newer idle one", () => {
    expect(
      foldedProjectStatus([
        { statusBucket: "done", statusEnteredAt: at(1) },
        { statusBucket: "running", statusEnteredAt: at(30) },
      ]),
    ).toBe("running");
  });

  it("breaks a tie on bucket by the most recently active workspace", () => {
    expect(
      foldedProjectStatus([
        { statusBucket: "done", statusEnteredAt: at(60) },
        { statusBucket: "done", statusEnteredAt: at(5) },
        { statusBucket: "done", statusEnteredAt: null },
      ]),
    ).toBe("done");
    // Two running workspaces: the representative is the newer one, which keeps the bucket.
    expect(
      foldedProjectStatus([
        { statusBucket: "running", statusEnteredAt: at(60) },
        { statusBucket: "running", statusEnteredAt: at(5) },
      ]),
    ).toBe("running");
  });

  it("shows done for a project with no workspaces", () => {
    expect(foldedProjectStatus([])).toBe("done");
  });

  it("shows the row's idle dot on a folded header whose project is done", () => {
    expect(foldedHeaderIndicator(true, "done")).toBe("idle");
    expect(foldedHeaderIndicator(true, "running")).toBe("badge");
    expect(foldedHeaderIndicator(false, "running")).toBeNull();
    expect(foldedHeaderIndicator(false, "done")).toBeNull();
  });
});
