import { describe, expect, it } from "vitest";
import {
  IDLE_TRUST_FLOW,
  isTrustConflict,
  planProjectTrust,
  projectNameFromPath,
  reduceTrustFlow,
  selectUntrustedProjectPath,
  trustFlowForPath,
  type TrustPlan,
} from "./project-trust-model";

describe("selectUntrustedProjectPath", () => {
  const projects = [
    { path: "/home/me/app", workspaceId: "w1" },
    { path: "/home/me/lib", workspaceId: "w9" },
  ];

  it("matches the attention raised for the active workspace", () => {
    expect(
      selectUntrustedProjectPath(projects, { workspaceId: "w1", projectRootPath: "/elsewhere" }),
    ).toBe("/home/me/app");
  });

  it("matches the active workspace's project root", () => {
    expect(
      selectUntrustedProjectPath(projects, { workspaceId: "w2", projectRootPath: "/home/me/lib" }),
    ).toBe("/home/me/lib");
  });

  it("returns null when the active workspace's project is trusted", () => {
    expect(
      selectUntrustedProjectPath(projects, { workspaceId: "w2", projectRootPath: "/home/me/x" }),
    ).toBeNull();
    expect(selectUntrustedProjectPath([], { workspaceId: "w1", projectRootPath: "" })).toBeNull();
  });
});

describe("planProjectTrust", () => {
  it("asks to confirm the gated sections with the hash they were read at", () => {
    expect(
      planProjectTrust({
        trusted: false,
        hash: "abc",
        sections: ["worktree.setup", "worktree.teardown", "scripts", "mcp", "future"],
      }),
    ).toEqual({
      kind: "confirm",
      hash: "abc",
      sections: ["setup", "teardown", "scripts", "mcp", "future"],
    });
  });

  it("has nothing to confirm once trusted or without gated sections", () => {
    expect(planProjectTrust({ trusted: true, hash: "abc", sections: ["scripts"] })).toEqual({
      kind: "nothing",
    });
    expect(planProjectTrust({ trusted: true, hash: null, sections: [] })).toEqual({
      kind: "nothing",
    });
  });
});

describe("projectNameFromPath", () => {
  it("uses the last path segment", () => {
    expect(projectNameFromPath("/home/me/app/")).toBe("app");
    expect(projectNameFromPath("C:\\code\\app")).toBe("app");
  });
});

describe("reduceTrustFlow", () => {
  const confirmPlan: TrustPlan = { kind: "confirm", hash: "h1", sections: ["scripts"] };

  it("opens the confirmation when the review lists something to trust", () => {
    const reviewing = reduceTrustFlow(IDLE_TRUST_FLOW, {
      type: "review",
      path: "/a",
      changed: false,
    });
    expect(reduceTrustFlow(reviewing, { type: "reviewed", path: "/a", plan: confirmPlan })).toEqual(
      {
        kind: "confirming",
        path: "/a",
        review: { hash: "h1", sections: ["scripts"] },
        changed: false,
      },
    );
  });

  it("drops a review result for a project that is no longer reviewed", () => {
    const reviewing = reduceTrustFlow(IDLE_TRUST_FLOW, {
      type: "review",
      path: "/b",
      changed: false,
    });
    expect(reduceTrustFlow(reviewing, { type: "reviewed", path: "/a", plan: confirmPlan })).toBe(
      reviewing,
    );
    expect(trustFlowForPath(reviewing, "/a")).toBe(IDLE_TRUST_FLOW);
  });

  it("says there is nothing to trust instead of doing nothing", () => {
    const reviewing = reduceTrustFlow(IDLE_TRUST_FLOW, {
      type: "review",
      path: "/a",
      changed: false,
    });
    expect(
      reduceTrustFlow(reviewing, { type: "reviewed", path: "/a", plan: { kind: "nothing" } }),
    ).toEqual({ kind: "idle", path: "/a", notice: "nothing" });
  });

  it("keeps the changed flag when a conflict re-runs the review", () => {
    const reviewing = reduceTrustFlow(IDLE_TRUST_FLOW, {
      type: "review",
      path: "/a",
      changed: true,
    });
    const confirming = reduceTrustFlow(reviewing, {
      type: "reviewed",
      path: "/a",
      plan: confirmPlan,
    });
    expect(confirming).toMatchObject({ kind: "confirming", changed: true });
  });

  it("reports a failure only for the project it ran for", () => {
    const reviewing = reduceTrustFlow(IDLE_TRUST_FLOW, {
      type: "review",
      path: "/a",
      changed: false,
    });
    expect(reduceTrustFlow(reviewing, { type: "failed", path: "/b" })).toBe(reviewing);
    expect(reduceTrustFlow(reviewing, { type: "failed", path: "/a" })).toEqual({
      kind: "idle",
      path: "/a",
      notice: "failed",
    });
  });
});

describe("isTrustConflict", () => {
  it("matches the daemon's conflict code only", () => {
    expect(isTrustConflict(Object.assign(new Error("x"), { code: "conflict" }))).toBe(true);
    expect(isTrustConflict(Object.assign(new Error("x"), { code: "internal" }))).toBe(false);
    expect(isTrustConflict("conflict")).toBe(false);
  });
});
