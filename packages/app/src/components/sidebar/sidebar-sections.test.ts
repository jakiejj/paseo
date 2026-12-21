import { describe, expect, it } from "vitest";
import type {
  SidebarProjectEntry,
  SidebarWorkspacePlacement,
} from "@/hooks/sidebar-workspaces-view-model";
import {
  originAgentId,
  planFavoritesImport,
  planProjectFavoriteToggle,
  recentWindowMs,
  splitSidebarSections,
  type FavoriteCandidate,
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

describe("synced favorites", () => {
  // Hosts a and b run the Rust daemon; host ts runs the TypeScript daemon.
  const isRustHost = (serverId: string) => serverId !== "ts";
  const repo = {
    ...project("repo", [
      placement("a-main", "repo"),
      placement("a-old", "repo"),
      placement("b-old", "repo", "b"),
      placement("b-new", "repo", "b"),
    ]),
    aliases: ["repo", "alias"],
  };
  const mixed = project("mixed", [placement("m", "mixed"), placement("t", "mixed", "ts")]);
  const candidate = (overrides: Partial<FavoriteCandidate> = {}): FavoriteCandidate => ({
    workspaceKind: "worktree",
    createdAt: hoursAgo(10),
    ...overrides,
  });
  const candidates = (overrides: Record<string, Partial<FavoriteCandidate>> = {}) =>
    new Map(
      Object.entries({
        "a:a-main": candidate({ workspaceKind: "local_checkout", createdAt: hoursAgo(50) }),
        "a:a-old": candidate({ createdAt: hoursAgo(1) }),
        "b:b-old": candidate({ createdAt: hoursAgo(5) }),
        "b:b-new": candidate({ createdAt: hoursAgo(2) }),
        "a:m": candidate(),
        "ts:t": candidate(),
        ...Object.fromEntries(
          Object.entries(overrides).map(([key, value]) => [key, candidate(value)]),
        ),
      }),
    );
  const sectionEntries = (map: Map<string, FavoriteCandidate>) =>
    new Map([...map].map(([key, value]) => [key, entry({ favorite: value.favorite })]));

  it("shows a project as a favorite when any workspace on any host is starred", () => {
    const result = splitSidebarSections({
      projects: [repo, mixed],
      entriesByKey: sectionEntries(candidates({ "b:b-old": { favorite: true } })),
      localActivityAtByKey: {},
      now: NOW,
      recentWindowMs: null,
      isRustHost,
    });
    expect(result.favorites).toEqual([repo]);
  });

  it("counts the device-local star only for projects on a TypeScript host", () => {
    const result = splitSidebarSections({
      projects: [repo, mixed],
      entriesByKey: sectionEntries(candidates()),
      projectFavorites: ["alias", "mixed"],
      localActivityAtByKey: {},
      now: NOW,
      recentWindowMs: null,
      isRustHost,
    });
    expect(result.favorites).toEqual([mixed]);
    expect(result.projects).toEqual([repo]);
  });

  it("stars the main checkout per Rust host, else the newest workspace, and keeps no local star", () => {
    expect(
      planProjectFavoriteToggle({
        project: repo,
        entriesByKey: candidates(),
        projectFavorites: ["other"],
        isRustHost,
      }),
    ).toEqual({
      favorite: true,
      writes: [
        { serverId: "a", workspaceId: "a-main", favorite: true },
        { serverId: "b", workspaceId: "b-new", favorite: true },
      ],
      projectFavorites: ["other"],
    });
  });

  it("stars a row spanning both kinds of host on the daemon and on the device", () => {
    expect(
      planProjectFavoriteToggle({
        project: mixed,
        entriesByKey: candidates(),
        projectFavorites: [],
        isRustHost,
      }),
    ).toEqual({
      favorite: true,
      writes: [{ serverId: "a", workspaceId: "m", favorite: true }],
      projectFavorites: ["mixed"],
    });
  });

  it("unstars by clearing every starred workspace on every host and the local star", () => {
    expect(
      planProjectFavoriteToggle({
        project: repo,
        entriesByKey: candidates({
          "a:a-old": { favorite: true, createdAt: hoursAgo(1) },
          "b:b-old": { favorite: true, createdAt: hoursAgo(5) },
        }),
        projectFavorites: ["alias", "other"],
        isRustHost,
      }),
    ).toEqual({
      favorite: false,
      writes: [
        { serverId: "a", workspaceId: "a-old", favorite: false },
        { serverId: "b", workspaceId: "b-old", favorite: false },
      ],
      projectFavorites: ["other"],
    });
  });

  it("imports local stars to one host, dropping only projects that live on Rust hosts alone", () => {
    const elsewhere = project("elsewhere", [placement("e", "elsewhere", "b")]);
    const plan = planFavoritesImport({
      serverId: "a",
      projects: [repo, mixed, elsewhere],
      entriesByKey: candidates(),
      projectFavorites: ["alias", "mixed", "elsewhere"],
      isRustHost,
    });
    expect(plan).toEqual({
      writes: [
        { serverId: "a", workspaceId: "a-main", favorite: true },
        { serverId: "a", workspaceId: "m", favorite: true },
      ],
      dropped: ["alias"],
    });
  });

  it("imports nothing to a host already starred and nothing to a TypeScript host", () => {
    const input = {
      projects: [repo],
      entriesByKey: candidates({ "a:a-old": { favorite: true } }),
      projectFavorites: ["repo"],
      isRustHost,
    };
    expect(planFavoritesImport({ ...input, serverId: "a" })).toEqual({
      writes: [],
      dropped: ["repo"],
    });
    expect(planFavoritesImport({ ...input, serverId: "ts" })).toEqual({ writes: [], dropped: [] });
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
