import { describe, expect, it } from "vitest";
import { foldWorkspaceList, RECENT_WINDOW_OPTIONS, type FoldWorkspace } from "./workspace-fold";

const HOUR = 60 * 60 * 1000;
const NOW = 1_000 * HOUR;

function ws(key: string, overrides: Partial<FoldWorkspace> = {}): FoldWorkspace {
  return {
    key,
    projectKey: "p1",
    favorite: false,
    bucket: "done",
    lastActivityAt: null,
    ...overrides,
  };
}

const base = { now: NOW, recentWindowMs: 24 * HOUR, expandedProjectKeys: new Set<string>() };

describe("foldWorkspaceList", () => {
  it("puts starred workspaces in favorites regardless of activity, and out of their project", () => {
    const result = foldWorkspaceList({
      ...base,
      workspaces: [ws("a", { favorite: true }), ws("b", { projectKey: "p2" })],
    });
    expect(result.favorites.map((w) => w.key)).toEqual(["a"]);
    expect(result.projects.map((p) => p.projectKey)).toEqual(["p2"]);
    expect(result.projects[0]?.visible.map((w) => w.key)).toEqual([]);
  });

  it("shows running, attention, and recently active workspaces; folds idle ones", () => {
    const result = foldWorkspaceList({
      ...base,
      workspaces: [
        ws("idle"),
        ws("running", { bucket: "running" }),
        ws("waiting", { bucket: "needs_input" }),
        ws("recent", { lastActivityAt: NOW - 2 * HOUR }),
        ws("stale", { lastActivityAt: NOW - 48 * HOUR }),
      ],
    });
    const [project] = result.projects;
    expect(project?.visible.map((w) => w.key)).toEqual(["running", "waiting", "recent"]);
    expect(project?.folded.map((w) => w.key)).toEqual(["idle", "stale"]);
    expect(project?.expanded).toBe(false);
  });

  it("reveals folded workspaces when the project is expanded", () => {
    const result = foldWorkspaceList({
      ...base,
      expandedProjectKeys: new Set(["p1"]),
      workspaces: [ws("idle"), ws("running", { bucket: "running" })],
    });
    const [project] = result.projects;
    expect(project?.visible.map((w) => w.key)).toEqual(["idle", "running"]);
    expect(project?.folded).toEqual([]);
    expect(project?.expanded).toBe(true);
  });

  it("has no fold row when nothing is idle", () => {
    const result = foldWorkspaceList({
      ...base,
      workspaces: [ws("running", { bucket: "running" })],
    });
    expect(result.projects[0]?.folded).toEqual([]);
  });

  it("shows every workspace when the recent window is 'always'", () => {
    const result = foldWorkspaceList({
      ...base,
      recentWindowMs: null,
      workspaces: [ws("idle"), ws("old", { lastActivityAt: 0 })],
    });
    expect(result.projects[0]?.visible.map((w) => w.key)).toEqual(["idle", "old"]);
    expect(result.projects[0]?.folded).toEqual([]);
  });

  it("keeps the input order within each project and project order by first appearance", () => {
    const result = foldWorkspaceList({
      ...base,
      workspaces: [
        ws("b1", { projectKey: "p2", bucket: "running" }),
        ws("a1", { projectKey: "p1", bucket: "running" }),
        ws("b2", { projectKey: "p2", bucket: "running" }),
      ],
    });
    expect(result.projects.map((p) => p.projectKey)).toEqual(["p2", "p1"]);
    expect(result.projects[0]?.visible.map((w) => w.key)).toEqual(["b1", "b2"]);
  });

  it("offers the recent window options with their durations", () => {
    expect(RECENT_WINDOW_OPTIONS.map((o) => o.value)).toEqual(["24h", "3d", "7d", "always"]);
    expect(RECENT_WINDOW_OPTIONS.find((o) => o.value === "24h")?.ms).toBe(24 * HOUR);
    expect(RECENT_WINDOW_OPTIONS.find((o) => o.value === "always")?.ms).toBeNull();
  });
});
