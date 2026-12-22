// How the app reads a workspace's version control from the Rust daemon's rows: jj repos, and the
// git-era shape while the daemon moves to jj (docs/jj.md). Every reader goes through these, so
// the views see one shape.

import type { WireProject, WireWorkspace } from "@/subscriptions/wire";

/** A jj repo (or, from a git-era daemon, a git one); unknown projects count, as the topic decides. */
export function isVcsProject(project: WireProject | undefined): boolean {
  if (!project) return true;
  return project.jj !== undefined || project.git === true;
}

/** A workspace Paseo added beside the project root (`added`; `worktree` from a git-era daemon). */
export function isAddedWorkspace(workspace: Pick<WireWorkspace, "kind">): boolean {
  return workspace.kind !== "main";
}

/** What the app shows where it showed a branch: the workspace's bookmark. */
export function workspaceBookmark(workspace: WireWorkspace): string | null {
  return workspace.bookmark ?? workspace.local_checkout?.branch ?? workspace.branch ?? null;
}

/** Whether the workspace is in a repo; without its project, whether it names a bookmark. */
export function isVcsWorkspace(
  workspace: WireWorkspace,
  project: WireProject | undefined,
): boolean {
  return project
    ? isVcsProject(project)
    : !!workspace.local_checkout || !!workspace.jj || workspaceBookmark(workspace) !== null;
}
