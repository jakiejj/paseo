import { describe, expect, it } from "vitest";
import { hostStateLabel, hostStateVisual } from "./host-status-dot";

describe("host state visuals", () => {
  it("draws connecting as a hollow ring and offline as a slashed dot, never a warning dot", () => {
    expect(hostStateVisual("connecting")).toBe("ring");
    expect(hostStateVisual("offline")).toBe("slashed");
    expect(hostStateVisual("online")).toBe("dot");
  });

  it("labels a host's state with its name, for screen readers", () => {
    expect(hostStateLabel("m1pro", "connecting")).toBe("m1pro connecting");
    expect(hostStateLabel("m1pro", "offline")).toBe("m1pro offline");
  });
});
