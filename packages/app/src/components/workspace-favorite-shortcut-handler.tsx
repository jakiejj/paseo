import { useGlobalWorkspaceFavoriteAction } from "@/hooks/use-global-workspace-favorite-action";

// Headless host for the favorite shortcut, kept apart from the root layout for the same reason as
// WorkspacePinShortcutHandler: a favorite toggle must not re-render the app shell.
export function WorkspaceFavoriteShortcutHandler() {
  useGlobalWorkspaceFavoriteAction();
  return null;
}
