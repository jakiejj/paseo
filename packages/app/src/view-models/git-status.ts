// A workspace's checkout status as the shared git views read it, mapped from the Rust daemon's
// `jj.status` topic (docs/jj.md). The TypeScript daemon sends this shape itself
// (`checkout_status_response`). The jj views (rust-v2/jj) read `jj.status` directly; this
// mapping keeps the shared header, explorer and diff panel working on a jj workspace.

import type { CheckoutStatusResponse } from "@getpaseo/protocol/messages";
import { stackChangeCount } from "@/rust-v2/model";
import type { Change, WorkspaceJj } from "@/rust-v2/wire";
import type { WireProject, WireWorkspace } from "@/subscriptions/wire";
import { projectRemoteUrl } from "./workspace";

export type CheckoutStatus = CheckoutStatusResponse["payload"];

/** Trunk as the user knows it: its bookmark (`main`), else the revset that found it. */
export function trunkName(trunk: Change): string {
  return trunk.bookmarks[0] ?? "trunk()";
}

function checkoutBranch(status: WorkspaceJj, workspace: WireWorkspace | undefined) {
  return status.bookmark?.name ?? workspace?.bookmark ?? null;
}

/** `status` is null outside a jj repo. */
export function toCheckoutStatus(
  cwd: string,
  status: WorkspaceJj | null,
  workspace: WireWorkspace | undefined,
  project: WireProject | undefined,
): CheckoutStatus {
  if (!status && workspace?.local_checkout) {
    return {
      cwd,
      requestId: "",
      error: null,
      isGit: true,
      isPaseoOwnedWorktree: false,
      repoRoot: workspace.path,
      mainRepoRoot: null,
      currentBranch: workspace.local_checkout.branch ?? null,
      isDirty: false,
      baseRef: null,
      aheadBehind: null,
      aheadOfOrigin: null,
      behindOfOrigin: null,
      hasRemote: false,
      remoteUrl: null,
    };
  }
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
  const trunk = trunkName(status.trunk);
  const tracked = status.bookmark?.remotes.some((remote) => remote.tracked) ?? false;
  const common = {
    cwd,
    error: null,
    requestId: "",
    isGit: true as const,
    repoRoot: workspace?.path ?? cwd,
    currentBranch: checkoutBranch(status, workspace),
    isDirty: status.files.length > 0,
    // The stack is always against trunk; "All changes" compares with it.
    comparisonBaseRef: trunk,
    upstreamRef: null,
    upstreamState: tracked ? ("tracked" as const) : ("none" as const),
    // jj does not count trunk's new changes; the jj views say "trunk moved" (isBehindTrunk).
    aheadBehind: { ahead: stackChangeCount(status), behind: 0 },
    aheadOfOrigin: null,
    behindOfOrigin: null,
    hasRemote: project?.remote !== undefined,
    remoteUrl: projectRemoteUrl(project),
  };
  if (workspace && workspace.kind !== "main" && project) {
    return { ...common, isPaseoOwnedWorktree: true, mainRepoRoot: project.path, baseRef: trunk };
  }
  return {
    ...common,
    isPaseoOwnedWorktree: false,
    mainRepoRoot: project?.path ?? null,
    baseRef: trunk,
  };
}
