import { describe, expect, it } from "vitest";
import type {
  SidebarProjectEntry,
  SidebarWorkspacePlacement,
} from "@/hooks/sidebar-workspaces-view-model";
import {
  originAgentId,
  recentWindowMs,
  splitSidebarSections,
  type SidebarSectionEntry,
  type SidebarSectionsInput,
} from "./sidebar-sections";

const HOUR = 60 * 60 * 1000;
const DAY = 24 * HOUR;
const NOW = 1_000 * HOUR;

function placement(id: string, projectViewKey: string, serverId = "a"): SidebarWorkspacePlacement {
  return {
    workspaceKey: `${serverId}:${id}`,
    serverId,
    workspaceId: id,
    projectViewKey,
    projectAliases: [projectViewKey],
    projectName: projectViewKey,
    projectKind: "git",
    workspaceKind: "worktree",
    name: id,
  };
}

function placements(ids: readonly string[], projectViewKey: string): SidebarWorkspacePlacement[] {
  return ids.map((id) => placement(id, projectViewKey));
}

function project(viewKey: string, workspaces: SidebarWorkspacePlacement[]): SidebarProjectEntry {
  return {
    viewKey,
    aliases: [viewKey],
    projectName: viewKey,
    projectKind: "git",
    iconWorkingDir: `/repo/${viewKey}`,
    hosts: [],
    workspaces,
  };
}

function entry(overrides: Partial<SidebarSectionEntry> = {}): SidebarSectionEntry {
  return { statusBucket: "done", statusEnteredAt: null, ...overrides };
}

const hoursAgo = (hours: number) => new Date(NOW - hours * HOUR);

function split(
  projects: SidebarProjectEntry[],
  entries: Record<string, SidebarSectionEntry>,
  options: Partial<SidebarSectionsInput> = {},
) {
  return splitSidebarSections({
    projects,
    entriesByKey: new Map(Object.entries(entries)),
    localActivityAtByKey: {},
    now: NOW,
    recentWindowMs: recentWindowMs("24h"),
    ...options,
  });
}

describe("project sections", () => {
  const repo = {
    ...project("repo", [placement("old", "repo"), placement("new", "repo", "b")]),
    aliases: ["repo", "alias"],
  };
  const other = project("other", placements(["busy"], "other"));
  const entries = {
    "b:new": entry({ statusEnteredAt: hoursAgo(1) }),
    "a:busy": entry({ statusBucket: "running" }),
  };
  it("promotes the complete cross-host project once and preserves workspace order", () => {
    const result = split([repo, other], entries);
    expect(result.recent).toEqual([other, repo]);
    expect(result.projects).toEqual([]);
    expect(result.nextChangeAt).toBe(NOW + 23 * HOUR);
  });
  it("favorites win over busy and recent, resolve aliases and sort by name", () => {
    const result = split([repo, other], entries, {
      projectFavorites: ["alias", "other"],
    });
    expect(result.favorites).toEqual([other, repo]);
    expect(result.recent).toEqual([]);
    expect(result.projects).toEqual([]);
    expect(result.nextChangeAt).toBeNull();
  });
  it("uses the latest device or host activity for expiry and retains a selected sibling", () => {
    const options = { localActivityAtByKey: { "a:old": NOW }, now: NOW + DAY };
    const rows = { ...entries, "a:old": entry() };
    expect(split([repo], rows, options).nextChangeAt).toBe(NOW + DAY);
    options.now++;
    expect(split([repo], rows, options).projects).toEqual([repo]);
    expect(split([repo], rows, { ...options, retainedRecentWorkspaceKey: "b:new" }).recent).toEqual(
      [repo],
    );
    expect(
      split([repo], rows, { ...options, recentWindowMs: recentWindowMs("3d") }).recent,
    ).toEqual([repo]);
  });
  it("turns Recent off even for busy projects and keeps empty projects", () => {
    const empty = project("empty", []);
    expect(split([other, empty], entries, { recentWindowMs: null }).projects).toEqual([
      other,
      empty,
    ]);
  });
});

describe("originAgentId", () => {
  it("reads the agent id from an agent origin's `<host id>/<agent id>`", () => {
    expect(originAgentId({ kind: "agent", sourceId: "host-a/agt_1" })).toBe("agt_1");
    expect(originAgentId({ kind: "agent", sourceId: "agt_2" })).toBe("agt_2");
  });

  it("is null for other origins and for an agent origin with no source", () => {
    expect(originAgentId({ kind: "schedule", sourceId: "host-a/sch_1" })).toBeNull();
    expect(originAgentId({ kind: "agent", sourceId: null })).toBeNull();
    expect(originAgentId({ kind: "agent", sourceId: "host-a/" })).toBeNull();
    expect(originAgentId(null)).toBeNull();
  });
});
