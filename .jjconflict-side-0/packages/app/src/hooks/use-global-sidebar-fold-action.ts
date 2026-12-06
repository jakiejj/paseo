import { useCallback } from "react";
import { toggleFoldAllSidebarProjects } from "@/components/sidebar/sidebar-fold-all";
import { useKeyboardActionHandler } from "@/hooks/use-keyboard-action-handler";
import type { KeyboardActionId } from "@/keyboard/keyboard-action-dispatcher";

const FOLD_ACTIONS: readonly KeyboardActionId[] = ["sidebar.projects.toggleFold"];

// Fold or unfold every project in the sidebar. Always available: the sidebar's own registration
// supplies the projects, so with no list mounted an unfold still clears.
export function useGlobalSidebarFoldAction() {
  const handle = useCallback(() => {
    toggleFoldAllSidebarProjects();
    return true;
  }, []);
  useKeyboardActionHandler({
    handlerId: "sidebar-fold-all-global",
    actions: FOLD_ACTIONS,
    enabled: true,
    priority: 0,
    handle,
  });
}
