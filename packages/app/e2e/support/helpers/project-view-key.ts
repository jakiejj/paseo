const projectIdByKey = new Map<string, string>();

/** Test clients report the projects they list or add, so a project key can find its placement. */
export function rememberProjectKeys(
  projects: Iterable<{ projectId: string; projectKey?: string }>,
): void {
  for (const project of projects) {
    if (project.projectKey) projectIdByKey.set(project.projectKey, project.projectId);
  }
}

/**
 * FORK(e2e-project-view-key): the key the app gives a project's sidebar group. This fork groups on
 * shared remotes and root commits only, so a project with a `host:` key is shown by its placement.
 */
export function projectEquivalenceViewKey(projectKey: string): string {
  const serverId = /^host:([^:]+):/.exec(projectKey)?.[1];
  if (!serverId) return projectKey;
  const projectId = projectIdByKey.get(projectKey);
  if (!projectId) throw new Error(`No test client has listed the project ${projectKey}`);
  return projectPlacementViewKey(serverId, projectId);
}

export function projectPlacementViewKey(serverId: string, projectId: string): string {
  return JSON.stringify([serverId, projectId]);
}
