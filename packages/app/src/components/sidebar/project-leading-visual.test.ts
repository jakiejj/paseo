import { describe, expect, it } from "vitest";
import { projectStatusBadgeKind } from "./project-leading-visual";

describe("projectStatusBadgeKind", () => {
  it("shows the host's dot while the host is not online, whatever the workspace's own status", () => {
    expect(
      projectStatusBadgeKind({ statusBucket: "running", hostDot: "offline", loading: false }),
    ).toBe("host");
    expect(
      projectStatusBadgeKind({ statusBucket: "done", hostDot: "connecting", loading: false }),
    ).toBe("host");
    expect(projectStatusBadgeKind({ statusBucket: null, hostDot: "offline", loading: true })).toBe(
      "host",
    );
  });

  it("shows the workspace's status badge while the host is online", () => {
    expect(projectStatusBadgeKind({ statusBucket: "running", hostDot: null, loading: false })).toBe(
      "bucket",
    );
    expect(
      projectStatusBadgeKind({ statusBucket: "needs_input", hostDot: null, loading: false }),
    ).toBe("bucket");
    expect(projectStatusBadgeKind({ statusBucket: null, hostDot: null, loading: true })).toBe(
      "bucket",
    );
  });

  it("shows no badge for an idle workspace on an online host", () => {
    expect(
      projectStatusBadgeKind({ statusBucket: "done", hostDot: null, loading: false }),
    ).toBeNull();
    expect(
      projectStatusBadgeKind({ statusBucket: null, hostDot: null, loading: false }),
    ).toBeNull();
  });
});
