import { i18n } from "@/i18n/i18next";
import { describe, expect, it } from "vitest";
import type {
  SidebarProjectEntry,
  SidebarWorkspaceEntry,
  SidebarWorkspacePlacement,
} from "@/hooks/use-sidebar-workspaces-list";
import { buildSidebarProjection } from "./sidebar-projection";
import { flattenSectionGroups } from "./sidebar-sections";

function makeWorkspace(
  id: string,
  statusBucket: SidebarWorkspaceEntry["statusBucket"] = "done",
  labels: string[] = [],
  projectViewKey = "project",
) {
  const placement: SidebarWorkspacePlacement = {
    workspaceKey: `srv:${id}`,
    serverId: "srv",
    workspaceId: id,
    projectViewKey,
    projectAliases: [projectViewKey],
    projectName: "Project",
    projectKind: "git",
    workspaceKind: "worktree",
    name: id,
  };
  const entry: SidebarWorkspaceEntry = {
    ...placement,
    workspaceDirectory: "",
    workspaceDirectoryLabel: "",
    title: null,
    currentBranch: null,
    statusBucket,
    statusEnteredAt: null,
    waitingOn: 0,
    archivingAt: null,
    diffStat: null,
    prHint: null,
    archiveHasUncommittedChanges: null,
    archiveUnpushedCommitCount: null,
    scripts: [],
    hasRunningScripts: false,
    labels,
  };
  return { placement, entry };
}

function makeProject(
  workspaces: SidebarWorkspacePlacement[],
  viewKey = "project",
): SidebarProjectEntry {
  return {
    viewKey,
    aliases: [viewKey],
    projectName: "Project",
    projectKind: "git",
    iconWorkingDir: `/repo/${viewKey}`,
    hosts: [
      {
        serverId: "srv",
        projectId: viewKey,
        iconWorkingDir: `/repo/${viewKey}`,
        worktreeSupport: "supported" as const,
      },
    ],
    workspaces,
  };
}

function projectionInput(options?: {
  groupMode?: "project" | "status";
  pinnedCollapsed?: boolean;
}) {
  const pinned = makeWorkspace("pinned", "running");
  const unpinned = makeWorkspace("unpinned", "needs_input");
  return {
    projects: [makeProject([pinned.placement, unpinned.placement])],
    pinnedKeys: {
      pinnedWorkspaceKeys: [pinned.placement.workspaceKey],
      pinnedAtByKey: { [pinned.placement.workspaceKey]: "2026-07-12T12:00:00.000Z" },
    },
    pinnedWorkspaceOrder: [],
    workspaceEntriesByKey: new Map([
      [pinned.entry.workspaceKey, pinned.entry],
      [unpinned.entry.workspaceKey, unpinned.entry],
    ]),
    projectNamesByViewKey: new Map([["project", "Project"]]),
    groupMode: options?.groupMode ?? ("project" as const),
    pinnedCollapsed: options?.pinnedCollapsed ?? false,
    favoritesCollapsed: false,
    recentCollapsed: false,
    foldedFavoriteProjectKeys: new Set<string>(),
    foldedRecentProjectKeys: new Set<string>(),
    projectsHidden: false,
    now: 0,
    localActivityAtByKey: {},
    recentWindowMs: null,
    collapsedProjectKeys: new Set<string>(),
    collapsedWorkspaceGroupKeys: new Set<string>(),
    t: i18n.t,
  };
}

/**
 * Two projects, one workspace each, both labelled — so every grouping mode puts rows from more
 * than one project on screen, and a mode that asked for fewer icons than it renders would show it.
 */
function twoProjectInput(groupMode: "project" | "status") {
  const first = makeWorkspace("first", "running", ["Urgent"], "project");
  const second = makeWorkspace("second", "needs_input", ["Backend"], "other-project");
  return {
    ...projectionInput({ groupMode }),
    projects: [makeProject([first.placement]), makeProject([second.placement], "other-project")],
    pinnedKeys: { pinnedWorkspaceKeys: [], pinnedAtByKey: {} },
    workspaceEntriesByKey: new Map([
      [first.entry.workspaceKey, first.entry],
      [second.entry.workspaceKey, second.entry],
    ]),
    projectNamesByViewKey: new Map([
      ["project", "Project"],
      ["other-project", "Other project"],
    ]),
  };
}

function projectWorkspaceIds(project: { workspaces: { workspaceId: string }[] }): string[] {
  return ids(project.workspaces);
}

function ids(targets: { workspaceId: string }[]): string[] {
  return targets.map((target) => target.workspaceId);
}

describe("buildSidebarProjection", () => {
  // The rule that outlived the bug it was written for: a project icon is fetched per project, so
  // whatever a mode groups by, the rows it produces can only reference projects already covered.
  for (const groupMode of ["project", "status"] as const) {
    it(`covers every row ${groupMode} grouping renders with a project icon target`, () => {
      const projection = buildSidebarProjection(twoProjectInput(groupMode));
      const covered = new Set(projection.projectIconTargets.map((target) => target.projectViewKey));

      // Every leading visual the sidebar can paint from this projection: pinned rows, grouped
      // rows, project headers and the rows under them.
      const renderedProjectViewKeys = new Set<string>();
      for (const entry of projection.pinnedGroups.pinnedChats) {
        renderedProjectViewKeys.add(entry.projectViewKey);
      }
      for (const group of projection.workspaceGroups) {
        for (const entry of group.rows) renderedProjectViewKeys.add(entry.projectViewKey);
      }
      for (const project of projection.pinnedGroups.unpinnedProjects) {
        renderedProjectViewKeys.add(project.viewKey);
        for (const entry of project.workspaces) renderedProjectViewKeys.add(entry.projectViewKey);
      }

      expect([...renderedProjectViewKeys].sort()).toEqual(["other-project", "project"]);
      expect([...renderedProjectViewKeys].filter((viewKey) => !covered.has(viewKey))).toEqual([]);
    });
  }

  it("uses one pin-aware projection for project rows and shortcut order", () => {
    const projection = buildSidebarProjection(projectionInput());

    expect(projection.pinnedGroups.pinnedChats.map((entry) => entry.workspaceId)).toEqual([
      "pinned",
    ]);
    const remainingProject = projection.pinnedGroups.unpinnedProjects[0];
    expect(remainingProject?.workspaces.map((entry) => entry.workspaceId)).toEqual(["unpinned"]);
    expect(projection.shortcutModel.shortcutTargets).toEqual([
      { serverId: "srv", workspaceId: "pinned" },
      { serverId: "srv", workspaceId: "unpinned" },
    ]);
  });

  it("keeps pinned chats above status groups and removes them from those groups", () => {
    const projection = buildSidebarProjection(projectionInput({ groupMode: "status" }));

    expect(projection.workspaceGroups.map((group) => group.key)).toEqual(["needs_input"]);
    expect(projection.workspaceGroups[0]?.rows.map((entry) => entry.workspaceId)).toEqual([
      "unpinned",
    ]);
    expect(projection.shortcutModel.shortcutTargets).toEqual([
      { serverId: "srv", workspaceId: "pinned" },
      { serverId: "srv", workspaceId: "unpinned" },
    ]);
  });

  it("does not number pinned chats while the pinned section is collapsed", () => {
    const projection = buildSidebarProjection(
      projectionInput({ groupMode: "status", pinnedCollapsed: true }),
    );

    expect(projection.shortcutModel.shortcutTargets).toEqual([
      { serverId: "srv", workspaceId: "unpinned" },
    ]);
  });

  describe("sections (Rust builds)", () => {
    const DAY = 24 * 60 * 60 * 1000;
    const NOW = 100 * DAY;
    function sectionsInput(overrides: {
      projectsHidden?: boolean;
      favoritesCollapsed?: boolean;
      foldedFavoriteProjectKeys?: ReadonlySet<string>;
      foldedRecentProjectKeys?: ReadonlySet<string>;
    }) {
      const favorite = makeWorkspace("favorite");
      favorite.entry.favorite = true;
      const recent = makeWorkspace("recent");
      recent.entry.statusEnteredAt = new Date(NOW - DAY / 2);
      const busy = makeWorkspace("busy", "running");
      busy.entry.statusEnteredAt = new Date(NOW - 3 * DAY);
      const idle = makeWorkspace("idle", "done", [], "other-project");
      idle.entry.statusEnteredAt = new Date(NOW - 3 * DAY);
      const all = [favorite, recent, busy, idle];
      return {
        ...projectionInput(),
        projects: [
          makeProject([favorite.placement, recent.placement, busy.placement]),
          makeProject([idle.placement], "other-project"),
        ],
        pinnedKeys: { pinnedWorkspaceKeys: [], pinnedAtByKey: {} },
        workspaceEntriesByKey: new Map(all.map(({ entry }) => [entry.workspaceKey, entry])),
        now: NOW,
        recentWindowMs: DAY,
        projectsHidden: overrides.projectsHidden ?? false,
        favoritesCollapsed: overrides.favoritesCollapsed ?? false,
        foldedFavoriteProjectKeys: overrides.foldedFavoriteProjectKeys ?? new Set<string>(),
        foldedRecentProjectKeys: overrides.foldedRecentProjectKeys ?? new Set<string>(),
      };
    }

    it("walks Favorites, then Recent, then the project groups", () => {
      const projection = buildSidebarProjection(sectionsInput({}));
      expect(ids(flattenSectionGroups(projection.sections.favorites))).toEqual(["favorite"]);
      expect(ids(flattenSectionGroups(projection.sections.recent))).toEqual(["busy", "recent"]);
      expect(projection.sections.projects.map(projectWorkspaceIds)).toEqual([[], ["idle"]]);
      expect(ids(projection.shortcutModel.shortcutTargets)).toEqual([
        "favorite",
        "busy",
        "recent",
        "idle",
      ]);
    });

    it("skips the project groups behind Show more and a collapsed section", () => {
      const projection = buildSidebarProjection(
        sectionsInput({ projectsHidden: true, favoritesCollapsed: true }),
      );
      expect(ids(projection.shortcutModel.shortcutTargets)).toEqual(["busy", "recent"]);
    });

    it("skips the rows of a project folded in one section, and only there", () => {
      // The fixture's favorite and recent rows share one project, "project".
      const favoriteFolded = buildSidebarProjection(
        sectionsInput({ foldedFavoriteProjectKeys: new Set(["project"]) }),
      );
      expect(ids(favoriteFolded.shortcutModel.shortcutTargets)).toEqual(["busy", "recent", "idle"]);
      // The fold hides rows; it does not move them out of the section.
      expect(ids(flattenSectionGroups(favoriteFolded.sections.favorites))).toEqual(["favorite"]);

      const recentFolded = buildSidebarProjection(
        sectionsInput({ foldedRecentProjectKeys: new Set(["project"]) }),
      );
      expect(ids(recentFolded.shortcutModel.shortcutTargets)).toEqual(["favorite", "idle"]);
    });
  });
});
