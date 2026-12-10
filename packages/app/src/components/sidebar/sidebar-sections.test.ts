import { describe, expect, it } from "vitest";
import type {
  SidebarProjectEntry,
  SidebarWorkspacePlacement,
} from "@/hooks/sidebar-workspaces-view-model";
import {
  flattenSectionGroups,
  originAgentId,
  recentWindowMs,
  splitSidebarSections,
  type SidebarSectionEntry,
  type SidebarSectionGroup,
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

function projectNames(groups: readonly SidebarSectionGroup[]): string[] {
  return groups.map((group) => group.projectName);
}

function entry(overrides: Partial<SidebarSectionEntry> = {}): SidebarSectionEntry {
  return { favorite: false, statusBucket: "done", statusEnteredAt: null, ...overrides };
}

const hoursAgo = (hours: number) => new Date(NOW - hours * HOUR);

const AGENT_MADE = { kind: "agent" } as const;

function split(
  projects: SidebarProjectEntry[],
  entries: Record<string, SidebarSectionEntry>,
  window: number | null = recentWindowMs("24h"),
  options: {
    now?: number;
    local?: Record<string, number>;
    retainedRecentWorkspaceKey?: string;
  } = {},
) {
  const input: SidebarSectionsInput = {
    projects,
    entriesByKey: new Map(Object.entries(entries)),
    localActivityAtByKey: options.local ?? {},
    retainedRecentWorkspaceKey: options.retainedRecentWorkspaceKey,
    now: options.now ?? NOW,
    recentWindowMs: window,
  };
  const result = splitSidebarSections(input);
  const keys = (list: SidebarWorkspacePlacement[]) => list.map((item) => item.workspaceKey);
  const groupKeys = (groups: readonly SidebarSectionGroup[]) =>
    groups.map((group) => [group.projectViewKey, keys(group.workspaces)] as const);
  return {
    nextChangeAt: result.nextChangeAt,
    favorites: keys(flattenSectionGroups(result.favorites)),
    recent: keys(flattenSectionGroups(result.recent)),
    fromAgents: keys(flattenSectionGroups(result.fromAgents)),
    favoriteGroups: groupKeys(result.favorites),
    recentGroups: groupKeys(result.recent),
    fromAgentsGroups: groupKeys(result.fromAgents),
    projects: result.projects.map((p) => [p.viewKey, keys(p.workspaces)] as const),
  };
}

/** Every row the split lists, in any section or project. */
function listedKeys(result: ReturnType<typeof split>): string[] {
  return [
    ...result.favorites,
    ...result.fromAgents,
    ...result.recent,
    ...result.projects.flatMap(([, ws]) => ws),
  ];
}

describe("splitSidebarSections", () => {
  it("puts starred workspaces in Favorites in sidebar order, even when they are recent", () => {
    const result = split(
      [
        project("p1", [placement("w1", "p1"), placement("w2", "p1")]),
        project("p2", [placement("w3", "p2")]),
      ],
      {
        "a:w1": entry(),
        "a:w2": entry({ favorite: true }),
        "a:w3": entry({ favorite: true, statusBucket: "running", statusEnteredAt: hoursAgo(1) }),
      },
    );
    expect(result.favorites).toEqual(["a:w2", "a:w3"]);
    expect(result.recent).toEqual([]);
    expect(result.projects).toEqual([
      ["p1", ["a:w1"]],
      ["p2", []],
    ]);
  });

  it("takes busy workspaces and ones active inside the window into Recent, busy then most recent", () => {
    const result = split(
      [
        project(
          "p1",
          ["old", "edge", "fresh", "busy", "stale"].map((id) => placement(id, "p1")),
        ),
      ],
      {
        "a:old": entry({ statusEnteredAt: hoursAgo(30) }),
        "a:edge": entry({ statusEnteredAt: hoursAgo(24) }),
        "a:fresh": entry({ statusEnteredAt: hoursAgo(2) }),
        "a:busy": entry({ statusBucket: "needs_input", statusEnteredAt: hoursAgo(48) }),
        "a:stale": entry(),
      },
    );
    expect(result.recent).toEqual(["a:busy", "a:fresh", "a:edge"]);
    expect(result.projects).toEqual([["p1", ["a:old", "a:stale"]]]);
  });

  it("widens with the window and turns Recent off with no window", () => {
    const projects = [project("p1", [placement("w1", "p1"), placement("w2", "p1")])];
    const entries = {
      "a:w1": entry({ statusEnteredAt: hoursAgo(60) }),
      "a:w2": entry({ statusBucket: "running", statusEnteredAt: hoursAgo(1) }),
    };
    expect(split(projects, entries, recentWindowMs("3d")).recent).toEqual(["a:w2", "a:w1"]);
    expect(split(projects, entries, recentWindowMs("7d")).nextChangeAt).toBe(NOW + 108 * HOUR);
    const off = split(projects, entries, recentWindowMs("off"));
    expect(off.recent).toEqual([]);
    expect(off.projects).toEqual([["p1", ["a:w1", "a:w2"]]]);
  });

  it("lists every workspace exactly once", () => {
    const projects = [
      project("p1", [placement("w1", "p1"), placement("w2", "p1"), placement("w3", "p1")]),
      project("p2", [placement("w4", "p2")]),
    ];
    const result = split(projects, {
      "a:w1": entry({ favorite: true, statusEnteredAt: hoursAgo(1) }),
      "a:w2": entry({ statusEnteredAt: hoursAgo(1) }),
      "a:w3": entry(),
      "a:w4": entry({ statusBucket: "failed" }),
    });
    const all = [...result.favorites, ...result.recent, ...result.projects.flatMap(([, ws]) => ws)];
    expect(all.sort()).toEqual(["a:w1", "a:w2", "a:w3", "a:w4"]);
  });

  it("keeps one group per cross-host project; rows moved up keep their host", () => {
    const result = split(
      [
        project("root:abc", [
          placement("w1", "root:abc", "mac"),
          placement("w2", "root:abc", "linux"),
        ]),
      ],
      {
        "mac:w1": entry({ statusEnteredAt: hoursAgo(1) }),
        "linux:w2": entry(),
      },
    );
    expect(result.recent).toEqual(["mac:w1"]);
    expect(result.projects).toEqual([["root:abc", ["linux:w2"]]]);
  });

  it("returns empty Favorites and Recent when nothing qualifies, and keeps unhydrated rows in place", () => {
    const result = split([project("p1", [placement("w1", "p1")]), project("empty", [])], {});
    expect(result.favorites).toEqual([]);
    expect(result.recent).toEqual([]);
    expect(result.projects).toEqual([
      ["p1", ["a:w1"]],
      ["empty", []],
    ]);
  });

  describe("membership follows activity both ways", () => {
    const projects = [project("p1", [placement("w1", "p1"), placement("w2", "p1")])];

    it("moves a workspace up on a device stamp and back down once the window passes", () => {
      const entries = { "a:w1": entry({ statusEnteredAt: hoursAgo(72) }), "a:w2": entry() };
      expect(split(projects, entries).recent).toEqual([]);

      const opened = { "a:w1": NOW - HOUR };
      const up = split(projects, entries, recentWindowMs("24h"), { local: opened });
      expect(up.recent).toEqual(["a:w1"]);
      expect(up.projects).toEqual([["p1", ["a:w2"]]]);
      expect(up.nextChangeAt).toBe(NOW + 23 * HOUR);

      const later = split(projects, entries, recentWindowMs("24h"), {
        local: opened,
        now: NOW + 23 * HOUR + 1,
      });
      expect(later.recent).toEqual([]);
      expect(later.projects).toEqual([["p1", ["a:w1", "a:w2"]]]);
      expect(later.nextChangeAt).toBeNull();
    });

    it("moves a workspace up while it is busy and keeps it there after it goes idle", () => {
      const busy = split(projects, {
        "a:w1": entry({ statusBucket: "running", statusEnteredAt: hoursAgo(72) }),
        "a:w2": entry(),
      });
      expect(busy.recent).toEqual(["a:w1"]);
      expect(busy.nextChangeAt).toBeNull();

      const idle = split(
        projects,
        { "a:w1": entry({ statusEnteredAt: hoursAgo(72) }), "a:w2": entry() },
        recentWindowMs("24h"),
        { local: { "a:w1": NOW } },
      );
      expect(idle.recent).toEqual(["a:w1"]);
    });

    it("does not promote an old workspace just because it is waiting", () => {
      const entries = {
        "a:w1": entry({ statusBucket: "waiting", statusEnteredAt: hoursAgo(72) }),
        "a:w2": entry(),
      };
      const result = split(projects, entries);
      expect(result.recent).toEqual([]);
      expect(result.projects).toEqual([["p1", ["a:w1", "a:w2"]]]);
    });

    it("stars from anywhere and unstars by activity", () => {
      const recentEntry = entry({ statusEnteredAt: hoursAgo(1) });
      const oldEntry = entry({ statusEnteredAt: hoursAgo(72) });
      const starred = split(projects, {
        "a:w1": { ...recentEntry, favorite: true },
        "a:w2": { ...oldEntry, favorite: true },
      });
      expect(starred.favorites).toEqual(["a:w1", "a:w2"]);
      expect(starred.recent).toEqual([]);
      expect(starred.nextChangeAt).toBeNull();

      const unstarred = split(projects, { "a:w1": recentEntry, "a:w2": oldEntry });
      expect(unstarred.favorites).toEqual([]);
      expect(unstarred.recent).toEqual(["a:w1"]);
      expect(unstarred.projects).toEqual([["p1", ["a:w2"]]]);
    });
  });

  describe("only turns count", () => {
    it("keeps Recent and Favorites stable when an unread badge clears", () => {
      const projects = [
        project("p1", [
          placement("older", "p1"),
          placement("newer", "p1"),
          placement("expired", "p1"),
          placement("favorite-old", "p1"),
          placement("favorite-new", "p1"),
        ]),
      ];
      const unread = (age: number, favorite = false) =>
        entry({ statusBucket: "attention", statusEnteredAt: hoursAgo(age), favorite });
      const entries = {
        "a:older": unread(2),
        "a:newer": entry({ statusEnteredAt: hoursAgo(1) }),
        "a:expired": unread(48),
        "a:favorite-old": unread(2, true),
        "a:favorite-new": entry({ favorite: true, statusEnteredAt: hoursAgo(1) }),
      };
      const read = { ...entries };
      for (const key of ["a:older", "a:expired", "a:favorite-old"] as const) {
        read[key] = { ...read[key], statusBucket: "done" };
      }
      const before = split(projects, entries);
      expect(before.recent).toEqual(["a:newer", "a:older"]);
      expect(before.favorites).toEqual(["a:favorite-new", "a:favorite-old"]);
      expect(split(projects, read)).toEqual(before);
    });

    it("keeps an expired selected Recent row until selection moves", () => {
      const projects = [project("p1", [placement("picked", "p1"), placement("old", "p1")])];
      const entries = {
        "a:picked": entry({ statusEnteredAt: hoursAgo(24) }),
        "a:old": entry({ statusEnteredAt: hoursAgo(48) }),
      };
      const window = recentWindowMs("24h");
      expect(split(projects, entries, window).recent).toEqual(["a:picked"]);
      const retained = split(projects, entries, window, {
        now: NOW + 1,
        retainedRecentWorkspaceKey: "a:picked",
      });
      expect(retained.recent).toEqual(["a:picked"]);
      expect(retained.nextChangeAt).toBeNull();
      expect(split(projects, entries, window, { now: NOW + 1 }).recent).toEqual([]);
    });

    // The view-model gives a workspace no activity time until one of its agents runs a turn, so
    // renames, model and mode switches and favorites leave the row under its project.
    it("keeps a metadata-only workspace under its project, beside a turn that did run", () => {
      const projects = [project("p1", [placement("edited", "p1"), placement("ran", "p1")])];
      const result = split(projects, {
        "a:edited": entry({ statusEnteredAt: null }),
        "a:ran": entry({ statusEnteredAt: hoursAgo(1) }),
      });
      expect(result.recent).toEqual(["a:ran"]);
      expect(result.projects).toEqual([["p1", ["a:edited"]]]);
    });
  });

  describe("grouped by project", () => {
    it("groups Recent by project, projects ordered by their newest workspace", () => {
      const projects = [
        project("alpha", [placement("a1", "alpha"), placement("a2", "alpha")]),
        project("beta", [placement("b1", "beta"), placement("b2", "beta")]),
      ];
      const result = split(projects, {
        "a:a1": entry({ statusEnteredAt: hoursAgo(5) }),
        "a:a2": entry({ statusEnteredAt: hoursAgo(1) }),
        "a:b1": entry({ statusEnteredAt: hoursAgo(2) }),
        "a:b2": entry({ statusBucket: "running", statusEnteredAt: hoursAgo(20) }),
      });
      // beta holds the busy row, so it leads; inside alpha the newer row comes first.
      expect(result.recentGroups).toEqual([
        ["beta", ["a:b2", "a:b1"]],
        ["alpha", ["a:a2", "a:a1"]],
      ]);
    });

    it("groups Favorites by project name, not by activity", () => {
      const projects = [
        project("zeta", [placement("z1", "zeta")]),
        project("alpha", [placement("a1", "alpha")]),
      ];
      const result = split(projects, {
        "a:z1": entry({ favorite: true, statusEnteredAt: hoursAgo(1) }),
        "a:a1": entry({ favorite: true }),
      });
      expect(result.favoriteGroups).toEqual([
        ["alpha", ["a:a1"]],
        ["zeta", ["a:z1"]],
      ]);
    });

    it("keeps one project's rows from two hosts in one group, each row keeping its host", () => {
      const projects = [
        project("root:abc", [
          placement("w1", "root:abc", "mac"),
          placement("w2", "root:abc", "linux"),
        ]),
      ];
      const result = split(projects, {
        "mac:w1": entry({ favorite: true }),
        "linux:w2": entry({ statusEnteredAt: hoursAgo(1) }),
      });
      expect(result.favoriteGroups).toEqual([["root:abc", ["mac:w1"]]]);
      expect(result.recentGroups).toEqual([["root:abc", ["linux:w2"]]]);
    });

    it("labels each group with its project's name", () => {
      const named = { ...project("p1", [placement("w1", "p1")]), projectName: "Shop" };
      const result = splitSidebarSections({
        projects: [named],
        entriesByKey: new Map([["a:w1", entry({ favorite: true })]]),
        localActivityAtByKey: {},
        now: NOW,
        recentWindowMs: DAY,
      });
      expect(projectNames(result.favorites)).toEqual(["Shop"]);
    });
  });

  describe("From agents", () => {
    it("takes agent-made workspaces, busy or idle, ahead of Recent", () => {
      const projects = [
        project("p1", placements(["made-busy", "made-old", "mine", "scheduled"], "p1")),
      ];
      const result = split(projects, {
        "a:made-busy": entry({
          origin: AGENT_MADE,
          statusBucket: "running",
          statusEnteredAt: hoursAgo(1),
        }),
        "a:made-old": entry({ origin: AGENT_MADE, statusEnteredAt: hoursAgo(72) }),
        "a:mine": entry({ origin: { kind: "device" }, statusEnteredAt: hoursAgo(1) }),
        "a:scheduled": entry({ origin: { kind: "schedule" } }),
      });
      expect(result.fromAgents).toEqual(["a:made-busy", "a:made-old"]);
      expect(result.recent).toEqual(["a:mine"]);
      expect(result.projects).toEqual([["p1", ["a:scheduled"]]]);
    });

    it("gives Favorites precedence, and takes the workspace back once it is unstarred", () => {
      const projects = [project("p1", [placement("w1", "p1")])];
      const made = entry({ origin: AGENT_MADE, statusBucket: "running" });
      const starred = split(projects, { "a:w1": { ...made, favorite: true } });
      expect(starred.favorites).toEqual(["a:w1"]);
      expect(starred.fromAgents).toEqual([]);
      expect(starred.recent).toEqual([]);

      const unstarred = split(projects, { "a:w1": made });
      expect(unstarred.favorites).toEqual([]);
      expect(unstarred.fromAgents).toEqual(["a:w1"]);
    });

    it("keeps membership when the workspace is opened or prompted, and with Recent off", () => {
      const projects = [project("p1", [placement("w1", "p1")])];
      const entries = { "a:w1": entry({ origin: AGENT_MADE, statusEnteredAt: hoursAgo(72) }) };
      expect(split(projects, entries).fromAgents).toEqual(["a:w1"]);
      const opened = split(projects, entries, recentWindowMs("24h"), { local: { "a:w1": NOW } });
      expect(opened.fromAgents).toEqual(["a:w1"]);
      expect(opened.recent).toEqual([]);
      expect(split(projects, entries, recentWindowMs("off")).fromAgents).toEqual(["a:w1"]);
      // From agents never ages out, so it schedules no re-split.
      expect(split(projects, entries).nextChangeAt).toBeNull();
    });

    it("groups by project, projects ordered by their newest workspace like Recent", () => {
      const projects = [
        project("alpha", [placement("a1", "alpha"), placement("a2", "alpha")]),
        project("beta", [placement("b1", "beta")]),
        project("gamma", [placement("g1", "gamma")]),
      ];
      const result = split(projects, {
        "a:a1": entry({ origin: AGENT_MADE, statusEnteredAt: hoursAgo(50) }),
        "a:a2": entry({ origin: AGENT_MADE, statusEnteredAt: hoursAgo(3) }),
        "a:b1": entry({ origin: AGENT_MADE, statusBucket: "needs_input" }),
        "a:g1": entry({ origin: AGENT_MADE, statusEnteredAt: hoursAgo(1) }),
      });
      // beta's row is busy, so it leads; then gamma's newer row; inside alpha the newer row first.
      expect(result.fromAgentsGroups).toEqual([
        ["beta", ["a:b1"]],
        ["gamma", ["a:g1"]],
        ["alpha", ["a:a2", "a:a1"]],
      ]);
    });

    it("lists every workspace exactly once", () => {
      const projects = [project("p1", placements(["w1", "w2", "w3", "w4"], "p1"))];
      const result = split(projects, {
        "a:w1": entry({ origin: AGENT_MADE, favorite: true }),
        "a:w2": entry({ origin: AGENT_MADE, statusBucket: "running" }),
        "a:w3": entry({ statusEnteredAt: hoursAgo(1) }),
        "a:w4": entry(),
      });
      expect(listedKeys(result).sort()).toEqual(["a:w1", "a:w2", "a:w3", "a:w4"]);
    });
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
