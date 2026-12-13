// Remove a project from every host that holds it, after confirming. Shared by every project header
// in the sidebar, so the Show more and section headers remove the same way.

import { useCallback } from "react";
import type { SidebarProjectEntry } from "@/hooks/use-sidebar-workspaces-list";
import { useRemoveProject } from "@/projects/use-remove-project";

export function useProjectRemoveAction({
  project,
  displayName,
}: {
  project: SidebarProjectEntry;
  displayName: string;
}): { handleRemoveProject: () => void; isRemovingProject: boolean } {
  const { isRemoving, removeProject } = useRemoveProject({ displayName, hosts: project.hosts });
  const handleRemoveProject = useCallback(() => {
    void removeProject();
  }, [removeProject]);
  return { handleRemoveProject, isRemovingProject: isRemoving };
}
