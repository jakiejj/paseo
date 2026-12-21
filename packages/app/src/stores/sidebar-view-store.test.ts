import { beforeEach, describe, expect, it, vi } from "vitest";
import type { StateStorage } from "zustand/middleware";
import {
  createSidebarViewStorage,
  hasActiveSidebarLabelFilter,
  migrateSidebarViewState,
  SIDEBAR_UNLABELLED_LABEL_KEY,
  useSidebarViewStore,
} from "./sidebar-view-store";

const asyncStorageEntries = vi.hoisted(() => new Map<string, string>());

vi.mock("@react-native-async-storage/async-storage", () => ({
  default: {
    getItem: async (name: string) => asyncStorageEntries.get(name) ?? null,
    setItem: async (name: string, value: string) => {
      asyncStorageEntries.set(name, value);
    },
    removeItem: async (name: string) => {
      asyncStorageEntries.delete(name);
    },
  },
}));

interface MemoryStorage extends StateStorage<Promise<void>> {
  reads: string[];
}

function createMemoryStorage(entries: Record<string, string | null>): MemoryStorage {
  const reads: string[] = [];
  return {
    reads,
    getItem: async (name) => {
      reads.push(name);
      return entries[name] ?? null;
    },
    setItem: async (name, value) => {
      entries[name] = value;
    },
    removeItem: async (name) => {
      entries[name] = null;
    },
  };
}

describe("sidebar view store", () => {
  beforeEach(() => {
    useSidebarViewStore.setState({
      workspaceSort: "created",
      showBackground: false,
      groupMode: "project",
      hostFilters: [],
      projectFilters: [],
      labelFilter: { labels: [] },
    });
  });

  it("toggles multiple hosts into and out of the filter", () => {
    const store = useSidebarViewStore.getState();
    store.toggleHostFilter("host-a");
    store.toggleHostFilter("host-b");

    expect(useSidebarViewStore.getState().hostFilters).toEqual(["host-a", "host-b"]);

    store.toggleHostFilter("host-a");

    expect(useSidebarViewStore.getState().hostFilters).toEqual(["host-b"]);

    store.clearHostFilters();

    expect(useSidebarViewStore.getState().hostFilters).toEqual([]);
  });

  it("keeps host filters that still point at available hosts", () => {
    const store = useSidebarViewStore.getState();
    store.toggleHostFilter("host-a");
    store.toggleHostFilter("host-b");

    store.reconcileHostFilters(["host-a", "host-b", "host-c"]);

    expect(useSidebarViewStore.getState().hostFilters).toEqual(["host-a", "host-b"]);
  });

  it("drops a host filter after that host is removed", () => {
    const store = useSidebarViewStore.getState();
    store.toggleHostFilter("host-a");
    store.toggleHostFilter("removed-host");

    store.reconcileHostFilters(["host-a"]);

    expect(useSidebarViewStore.getState().hostFilters).toEqual(["host-a"]);
  });

  it("migrates legacy per-host group modes to the new global mode", () => {
    expect(
      migrateSidebarViewState({
        groupModeByServerId: {
          "host-a": "project",
          "host-b": "status",
        },
      }),
    ).toEqual({
      workspaceSort: "created",
      showBackground: false,
      groupMode: "status",
      hostFilters: [],
      projectFilters: [],
      labelFilter: { labels: [] },
    });
  });

  it("maps the fold's always-show-all window to Recent off and drops its expanded projects", () => {
    expect(
      migrateSidebarViewState({ recentWindow: "always", expandedFoldProjectKeys: ["p1"] }),
    ).toMatchObject({ recentWindow: "off" });
    expect(migrateSidebarViewState({ recentWindow: "always" })).not.toHaveProperty(
      "expandedFoldProjectKeys",
    );
  });

  it("migrates a pre-v2 single host filter to the multi-host list", () => {
    expect(
      migrateSidebarViewState({
        groupMode: "status",
        hostFilter: "host-a",
      }),
    ).toEqual({
      workspaceSort: "created",
      showBackground: false,
      groupMode: "status",
      hostFilters: ["host-a"],
      projectFilters: [],
      labelFilter: { labels: [] },
      recentWindow: "24h",
    });
  });

  it("keeps current persisted sidebar view state during version migration", () => {
    expect(
      migrateSidebarViewState({
        groupMode: "status",
        hostFilters: ["host-a", "host-b"],
      }),
    ).toEqual({
      workspaceSort: "created",
      showBackground: false,
      groupMode: "status",
      hostFilters: ["host-a", "host-b"],
      projectFilters: [],
      labelFilter: { labels: [] },
      recentWindow: "24h",
    });
  });

  it("clears only the label facet", () => {
    useSidebarViewStore.setState({
      groupMode: "status",
      hostFilters: ["host-a"],
      labelFilter: { labels: ["urgent", "blocked"] },
    });

    useSidebarViewStore.getState().clearLabelFilter();

    expect(useSidebarViewStore.getState()).toMatchObject({
      groupMode: "status",
      hostFilters: ["host-a"],
      labelFilter: { labels: [] },
    });
  });

  it("toggles a label on and off under one normalized identity", () => {
    const { toggleLabelFilter } = useSidebarViewStore.getState();
    const labels = () => useSidebarViewStore.getState().labelFilter.labels;

    toggleLabelFilter("Urgent");
    expect(labels()).toEqual(["urgent"]);
    expect(hasActiveSidebarLabelFilter(useSidebarViewStore.getState().labelFilter)).toBe(true);

    toggleLabelFilter(" URGENT ");
    expect(labels()).toEqual([]);
    expect(hasActiveSidebarLabelFilter(useSidebarViewStore.getState().labelFilter)).toBe(false);
  });

  it("filters Unlabelled alongside real labels without colliding with one", () => {
    const { toggleLabelFilter } = useSidebarViewStore.getState();

    toggleLabelFilter(SIDEBAR_UNLABELLED_LABEL_KEY);
    toggleLabelFilter("Urgent");
    expect(useSidebarViewStore.getState().labelFilter).toEqual({
      labels: [SIDEBAR_UNLABELLED_LABEL_KEY, "urgent"],
    });
  });

  it("re-keys a persisted label filter through the normalized identity, without duplicates", () => {
    expect(
      migrateSidebarViewState({
        labelFilter: { labels: [" Urgent ", "BLOCKED", "urgent"], match: "all" },
      }).labelFilter,
    ).toEqual({ labels: ["urgent", "blocked"] });
  });

  it("toggles multiple projects into and out of the filter", () => {
    const store = useSidebarViewStore.getState();
    store.toggleProjectFilter("project-a");
    store.toggleProjectFilter("project-b");

    expect(useSidebarViewStore.getState().projectFilters).toEqual(["project-a", "project-b"]);

    store.toggleProjectFilter("project-a");

    expect(useSidebarViewStore.getState().projectFilters).toEqual(["project-b"]);

    store.clearProjectFilters();

    expect(useSidebarViewStore.getState().projectFilters).toEqual([]);
  });

  it("keeps the other facets when the project filter is cleared", () => {
    useSidebarViewStore.setState({
      groupMode: "status",
      hostFilters: ["host-a"],
      projectFilters: ["project-a"],
      labelFilter: { labels: ["urgent"] },
    });

    useSidebarViewStore.getState().clearProjectFilters();

    expect(useSidebarViewStore.getState()).toMatchObject({
      groupMode: "status",
      hostFilters: ["host-a"],
      projectFilters: [],
      labelFilter: { labels: ["urgent"] },
    });
  });

  // The persisted schema is a `z.strictObject` behind `createValidatedPersistStorage`, so a key
  // the schema does not list fails the parse and takes every other sidebar setting down with it.
  it("carries a persisted project filter through the version migration", () => {
    expect(
      migrateSidebarViewState({
        groupMode: "project",
        hostFilters: ["host-a"],
        projectFilters: ["project-a", "project-b"],
      }),
    ).toEqual({
      workspaceSort: "created",
      showBackground: false,
      groupMode: "project",
      hostFilters: ["host-a"],
      projectFilters: ["project-a", "project-b"],
      labelFilter: { labels: [] },
      recentWindow: "24h",
    });
  });

  it("never keeps project filters from state the schema rejects", () => {
    expect(migrateSidebarViewState({ projectFilters: "project-a" })).toEqual({
      workspaceSort: "created",
      showBackground: false,
      groupMode: "project",
      hostFilters: [],
      projectFilters: [],
      labelFilter: { labels: [] },
    });
  });

  it("carries the ungrouped arrangement and its sort through the version migration", () => {
    expect(
      migrateSidebarViewState({ groupMode: "none", workspaceSort: "statusChange" }),
    ).toMatchObject({ groupMode: "none", workspaceSort: "statusChange" });
    expect(migrateSidebarViewState({ groupMode: "none", workspaceSort: "status" })).toMatchObject({
      groupMode: "none",
      workspaceSort: "status",
    });
  });

  it("keeps starred projects through the version migration", () => {
    expect(
      migrateSidebarViewState({
        groupMode: "project",
        workspaceSort: "lastTurn",
        projectFavorites: ["remote:github.com/acme/app", '["host-a","prj_1"]'],
      }),
    ).toMatchObject({
      workspaceSort: "lastTurn",
      projectFavorites: ["remote:github.com/acme/app", '["host-a","prj_1"]'],
    });
  });

  it("keeps the hosts the local stars were imported to through the version migration", () => {
    expect(
      migrateSidebarViewState({ projectFavorites: ["root:abc"], favoritesImportedHosts: ["a"] }),
    ).toMatchObject({ projectFavorites: ["root:abc"], favoritesImportedHosts: ["a"] });
  });

  it("drops imported stars and records the host once", () => {
    useSidebarViewStore.setState({
      projectFavorites: ["root:abc", "remote:x", "root:ts"],
      favoritesImportedHosts: [],
    });
    const store = useSidebarViewStore.getState();
    store.completeFavoritesImport("host-a", ["root:abc", "remote:x"]);
    store.completeFavoritesImport("host-a", []);
    expect(useSidebarViewStore.getState()).toMatchObject({
      projectFavorites: ["root:ts"],
      favoritesImportedHosts: ["host-a"],
    });
  });

  it("keeps starred projects when migrating the legacy per-host group modes", () => {
    expect(
      migrateSidebarViewState({
        groupModeByServerId: { "host-a": "status" },
        projectFavorites: ["root:abc123"],
      }),
    ).toMatchObject({ groupMode: "status", projectFavorites: ["root:abc123"] });
  });

  it("keeps the arrangement a newer build saved alongside a field this build does not know", () => {
    expect(
      migrateSidebarViewState({
        groupMode: "status",
        workspaceSort: "manual",
        hostFilters: ["host-a"],
        fieldFromANewerBuild: true,
      }),
    ).toMatchObject({ groupMode: "status", workspaceSort: "manual", hostFilters: ["host-a"] });
  });

  it("keeps the stored sort when the grouping changes", () => {
    const store = useSidebarViewStore.getState();
    store.setWorkspaceSort("manual");

    store.setGroupMode("none");
    store.setGroupMode("project");

    expect(useSidebarViewStore.getState()).toMatchObject({
      groupMode: "project",
      workspaceSort: "manual",
    });
  });

  it("falls back to the legacy storage key when the new key is empty", async () => {
    const storage = createMemoryStorage({
      "sidebar-view": null,
      "sidebar-group-mode": JSON.stringify({
        state: { groupModeByServerId: { "host-a": "status" } },
        version: 0,
      }),
    });

    const value = await createSidebarViewStorage(storage).getItem("sidebar-view");

    expect(value).toBe(
      JSON.stringify({
        state: { groupModeByServerId: { "host-a": "status" } },
        version: 0,
      }),
    );
    expect(storage.reads).toEqual(["sidebar-view", "sidebar-group-mode"]);
  });

  it("uses the new storage key without reading the legacy key when current state exists", async () => {
    const storage = createMemoryStorage({
      "sidebar-view": JSON.stringify({
        state: { groupMode: "project", hostFilters: ["host-a"] },
        version: 2,
      }),
      "sidebar-group-mode": JSON.stringify({
        state: { groupModeByServerId: { "host-b": "status" } },
        version: 0,
      }),
    });

    const value = await createSidebarViewStorage(storage).getItem("sidebar-view");

    expect(value).toBe(
      JSON.stringify({
        state: { groupMode: "project", hostFilters: ["host-a"] },
        version: 2,
      }),
    );
    expect(storage.reads).toEqual(["sidebar-view"]);
  });
});

it("defaults to Created and persists activity-based sort choices across migration", () => {
  expect(migrateSidebarViewState({}).workspaceSort).toBe("created");
  expect(
    migrateSidebarViewState({ workspaceSort: "lastPrompt", groupMode: "status" }),
  ).toMatchObject({ workspaceSort: "lastPrompt", groupMode: "status" });
  expect(migrateSidebarViewState({ workspaceSort: "lastTurn" }).workspaceSort).toBe("lastTurn");
});

it("retains the manual sorting preference on reload", () => {
  expect(migrateSidebarViewState({ workspaceSort: "manual" }).workspaceSort).toBe("manual");
});

describe("sidebar view store hydration", () => {
  beforeEach(() => {
    asyncStorageEntries.clear();
  });

  it("keeps starred projects and the sort saved by the current build across a relaunch", async () => {
    const favorites = ["remote:github.com/acme/app", '["host-a","prj_1"]', "root:abc123"];
    asyncStorageEntries.set(
      "sidebar-view",
      JSON.stringify({
        state: {
          workspaceSort: "lastTurn",
          showBackground: false,
          groupMode: "project",
          hostFilters: [],
          projectFilters: [],
          labelFilter: { labels: [] },
          projectFavorites: favorites,
          recentWindow: "24h",
        },
        version: 9,
      }),
    );

    await useSidebarViewStore.persist.rehydrate();

    expect(useSidebarViewStore.getState()).toMatchObject({
      workspaceSort: "lastTurn",
      projectFavorites: favorites,
    });
    expect(JSON.parse(asyncStorageEntries.get("sidebar-view") ?? "null")).toMatchObject({
      state: { workspaceSort: "lastTurn", projectFavorites: favorites },
      version: 9,
    });
  });

  it("persists the imported hosts in an entry an older build still parses", async () => {
    // Set first: a state change writes the entry.
    useSidebarViewStore.setState({ favoritesImportedHosts: [] });
    asyncStorageEntries.set(
      "sidebar-view",
      JSON.stringify({
        state: {
          workspaceSort: "created",
          showBackground: false,
          groupMode: "project",
          hostFilters: [],
          projectFilters: [],
          labelFilter: { labels: [] },
          projectFavorites: ["root:abc"],
          recentWindow: "24h",
        },
        version: 9,
      }),
    );
    await useSidebarViewStore.persist.rehydrate();
    expect(useSidebarViewStore.getState()).toMatchObject({
      projectFavorites: ["root:abc"],
      favoritesImportedHosts: [],
    });
    useSidebarViewStore.getState().completeFavoritesImport("host-a", ["root:abc"]);
    const saved = JSON.parse(asyncStorageEntries.get("sidebar-view") ?? "null");
    expect(saved).toMatchObject({
      state: { projectFavorites: [], favoritesImportedHosts: ["host-a"] },
      version: 9,
    });
    // The schema of builds before the import: non-strict, so the new field is ignored.
    expect(migrateSidebarViewState(saved.state)).toMatchObject({ projectFavorites: [] });
  });
});
