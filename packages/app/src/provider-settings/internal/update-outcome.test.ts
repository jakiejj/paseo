import { describe, expect, it } from "vitest";
import {
  finishUpdate,
  observeRefresh,
  readUpdateOutcome,
  startUpdate,
  type UpdatePhase,
} from "./update-outcome";

function settle(phase: UpdatePhase, version: string | null): UpdatePhase {
  const seen = observeRefresh(phase, { refreshing: true, version: "stale" });
  return observeRefresh(seen, { refreshing: false, version });
}

describe("update outcome", () => {
  it("waits for the refreshed inspection before reporting a version", () => {
    const finished = finishUpdate(startUpdate("2.1.340"));
    expect(readUpdateOutcome(finished)).toBeNull();
    expect(observeRefresh(finished, { refreshing: false, version: "2.1.340" })).toBe(finished);
    expect(readUpdateOutcome(settle(finished, "2.1.346"))).toEqual({
      kind: "changed",
      from: "2.1.340",
      to: "2.1.346",
    });
  });

  it("reports an unchanged version as already up to date", () => {
    const done = settle(finishUpdate(startUpdate("2.1.346")), "2.1.346");
    expect(readUpdateOutcome(done)).toEqual({ kind: "unchanged", version: "2.1.346" });
  });

  it("shows only the new version when the old one was unknown", () => {
    const done = settle(finishUpdate(startUpdate(null)), "2.1.346");
    expect(readUpdateOutcome(done)).toEqual({ kind: "installed", version: "2.1.346" });
  });

  it("shows nothing when the new version is unknown", () => {
    const done = settle(finishUpdate(startUpdate("2.1.340")), null);
    expect(readUpdateOutcome(done)).toBeNull();
  });

  it("shows nothing while updating or after a failure", () => {
    const updating = startUpdate("2.1.340");
    expect(readUpdateOutcome(updating)).toBeNull();
    expect(observeRefresh(updating, { refreshing: false, version: "2.1.346" })).toBe(updating);
  });
});
