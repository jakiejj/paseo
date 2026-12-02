// A workspace's checkout status as the app shows it, mapped from the Rust daemon's `git.status`
// topic (D10 stage 2). The TypeScript daemon sends this shape itself (`checkout_status_response`).

import type { CheckoutStatusResponse } from "@getpaseo/protocol/messages";
import type { WireGitStatus, WireProject, WireWorkspace } from "@/subscriptions/wire";
import { projectRemoteUrl } from "./workspace";

export type CheckoutStatus = CheckoutStatusResponse["payload"];

// The app ties "Paseo-owned worktree" to having a main checkout and a base branch.
function worktreeOwnership(
  status: WireGitStatus,
  workspace: WireWorkspace | undefined,
  project: WireProject | undefined,
) {
  const upstreamBranch = status.upstream?.replace(/^[^/]+\//, "") ?? null;
  if (workspace?.kind === "worktree" && project) {
    return {
      isPaseoOwnedWorktree: true as const,
      mainRepoRoot: project.path,
      baseRef: workspace.base ?? status.base?.ref ?? upstreamBranch ?? "main",
    };
  }
  return {
    isPaseoOwnedWorktree: false as const,
    mainRepoRoot: project?.path ?? null,
    baseRef: status.base?.ref ?? upstreamBranch,
  };
}

function upstreamState(gone: boolean, tracked: boolean): "gone" | "tracked" | "none" {
  if (gone) return "gone";
  return tracked ? "tracked" : "none";
}

/**
 * `aheadBehind` counts against the base branch and `*OfOrigin` against the upstream. Without a
 * base, the upstream counts stand in.
 */
function aheadBehind(status: WireGitStatus, tracked: boolean) {
  if (status.base) return { ahead: status.base.ahead, behind: status.base.behind };
  return tracked ? { ahead: status.ahead, behind: status.behind } : null;
}

/** `status` is null outside a git checkout. */
export function toCheckoutStatus(
  cwd: string,
  status: WireGitStatus | null,
  workspace: WireWorkspace | undefined,
  project: WireProject | undefined,
): CheckoutStatus {
  if (!status) {
    return {
      cwd,
      error: null,
      requestId: "",
      isGit: false,
      isPaseoOwnedWorktree: false,
      repoRoot: null,
      currentBranch: null,
      isDirty: null,
      baseRef: null,
      aheadBehind: null,
      aheadOfOrigin: null,
      behindOfOrigin: null,
      hasRemote: false,
      remoteUrl: null,
    };
  }
  const gone = status.upstream_gone === true;
  const upstream = status.upstream ?? null;
  const tracked = upstream !== null && !gone;
  const owned = worktreeOwnership(status, workspace, project);
  return {
    cwd,
    error: null,
    requestId: "",
    isGit: true,
    ...owned,
    repoRoot: workspace?.path ?? cwd,
    currentBranch: status.branch ?? null,
    isDirty: status.files.length > 0,
    // The branch "All changes" compares against: the upstream, else a worktree's base branch.
    comparisonBaseRef: upstream ?? (owned.isPaseoOwnedWorktree ? owned.baseRef : null),
    upstreamRef: tracked ? `refs/remotes/${upstream}` : null,
    upstreamState: upstreamState(gone, tracked),
    aheadBehind: aheadBehind(status, tracked),
    aheadOfOrigin: tracked ? status.ahead : null,
    behindOfOrigin: tracked ? status.behind : null,
    hasRemote: upstream !== null,
    remoteUrl: projectRemoteUrl(project),
  };
}
