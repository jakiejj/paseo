import type { TFunction } from "i18next";
import type { SidebarWorkspaceEntry } from "@/hooks/use-sidebar-workspaces-list";
import type { WorkspaceTitleSource } from "@/hooks/use-settings";
import { getStatusBucketLabel } from "@/hooks/sidebar-status-view-model";
import type { HostBadgeModel } from "@/hosts/appearance";
import { resolveRowTitle } from "@/projects/placement-label";

export function resolveSidebarWorkspacePrimaryLabel(input: {
  workspace: Pick<SidebarWorkspaceEntry, "name" | "currentBranch">;
  workspaceTitleSource: WorkspaceTitleSource;
}): string {
  if (input.workspaceTitleSource === "branch") {
    return input.workspace.currentBranch ?? input.workspace.name;
  }
  return input.workspace.name;
}

export function resolveSidebarWorkspaceAccessibilityLabel(input: {
  workspace: Pick<SidebarWorkspaceEntry, "name" | "currentBranch" | "statusBucket">;
  workspaceTitleSource: WorkspaceTitleSource;
  leadingProjectName?: string | null;
  hostBadgeLabel?: string | null;
  pullRequestLabel?: string | null;
  serviceLabel?: string | null;
  t: TFunction;
}): string {
  return [
    input.leadingProjectName,
    resolveSidebarWorkspacePrimaryLabel(input),
    input.hostBadgeLabel,
    input.pullRequestLabel,
    input.serviceLabel,
    input.workspace.statusBucket === "done"
      ? null
      : getStatusBucketLabel(input.workspace.statusBucket, input.t),
  ]
    .filter((label): label is string => Boolean(label))
    .join(", ");
}

/** The row title: the workspace's own title, or `host · folder` when its group spans placements. */
export function resolveSidebarRowTitle(input: {
  workspace: Pick<
    SidebarWorkspaceEntry,
    "name" | "currentBranch" | "workspaceDirectory" | "spansPlacements"
  >;
  workspaceTitleSource: WorkspaceTitleSource;
  hostBadge?: Pick<HostBadgeModel, "label"> | null;
}): string {
  return resolveRowTitle({
    primary: resolveSidebarWorkspacePrimaryLabel(input),
    spansPlacements: input.workspace.spansPlacements ?? false,
    hostLabel: input.hostBadge?.label ?? null,
    directory: input.workspace.workspaceDirectory,
  });
}
