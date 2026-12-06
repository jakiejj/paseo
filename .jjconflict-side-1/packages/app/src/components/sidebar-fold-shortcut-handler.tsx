import { useGlobalSidebarFoldAction } from "@/hooks/use-global-sidebar-fold-action";

// Headless host for the fold-all shortcut, kept out of the root layout like the other shortcut
// handlers, so a fold does not re-render the app shell.
export function SidebarFoldShortcutHandler() {
  useGlobalSidebarFoldAction();
  return null;
}
