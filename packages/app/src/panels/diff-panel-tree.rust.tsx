// Rust builds: the changes tree slot shows the jj changes panel (docs/jj.md, "Changes panel")
// instead of the git staged/unstaged surface. A working-copy file opens in the diff panel.

import { useCallback, type ComponentType } from "react";
import { usePaneContext } from "@/panels/pane-context";
import { JjChangesPanel } from "@/rust-v2/jj/changes-panel";

function JjChangesTreePanel() {
  const { workspace, commands } = usePaneContext();
  const { openPreferredTarget } = commands;
  const openFile = useCallback(
    (path: string) =>
      openPreferredTarget(
        { kind: "working_diff", focusPath: path, focusRequestId: Date.now() },
        "diffs",
      ),
    [openPreferredTarget],
  );
  return (
    <JjChangesPanel
      serverId={workspace.serverId}
      workspaceId={workspace.workspaceId}
      onOpenWorkingCopyFile={openFile}
    />
  );
}

export const changesTreePanelOverride: ComponentType | null = JjChangesTreePanel;
