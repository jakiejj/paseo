import { useCallback } from "react";
import { toggleFoldAllSidebarProjects } from "@/components/sidebar/sidebar-fold-all";
import { useActionHandler } from "@/actions";

// Fold or unfold every project in the sidebar. Always available: the sidebar's own registration
// supplies the projects, so with no list mounted an unfold still clears.
export function useGlobalSidebarFoldAction() {
  const handle = useCallback(() => {
    toggleFoldAllSidebarProjects();
  }, []);
  useActionHandler("paseo/sidebar.projects.toggleFold", handle);
}
