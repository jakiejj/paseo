import type { Page } from "@playwright/test";
import { projectPlacementViewKey } from "./project-view-key";
import type { SeedDaemonClient } from "./seed-client";

/**
 * FORK(e2e-unfold-projects): this fork starts every sidebar project folded, while specs expect a
 * seeded project's rows on screen. Before each navigation, expand the projects the daemon has.
 *
 * Each project is expanded once per browser storage, so one a spec folds stays folded after a
 * reload. A project created after the last navigation keeps the product default.
 */
export async function unfoldProjectsOnNavigation(
  page: Page,
  input: { serverId: string; client: Pick<SeedDaemonClient, "listProjects"> },
): Promise<void> {
  let keys: string[] = [];

  const refresh = async () => {
    const { projects } = await input.client.listProjects();
    const next = projects.map((project) =>
      projectPlacementViewKey(input.serverId, project.projectId),
    );
    if (next.every((key) => keys.includes(key))) return;
    keys = Array.from(new Set([...keys, ...next]));
    await page.addInitScript((projectKeys: string[]) => {
      const storeKey = "sidebar-collapsed-sections";
      const seededKey = "@paseo:e2e-unfolded-projects";
      const seeded: string[] = JSON.parse(localStorage.getItem(seededKey) ?? "[]");
      const added = projectKeys.filter((key) => !seeded.includes(key));
      if (added.length === 0) return;
      const saved = JSON.parse(localStorage.getItem(storeKey) ?? '{"state":{},"version":0}');
      const expanded: string[] = saved.state.expandedProjectKeys ?? [];
      saved.state.expandedProjectKeys = Array.from(new Set([...expanded, ...added]));
      localStorage.setItem(storeKey, JSON.stringify(saved));
      localStorage.setItem(seededKey, JSON.stringify([...seeded, ...added]));
    }, keys);
  };

  const goto = page.goto.bind(page);
  page.goto = async (...args) => {
    await refresh();
    return goto(...args);
  };
  const reload = page.reload.bind(page);
  page.reload = async (...args) => {
    await refresh();
    return reload(...args);
  };
}
