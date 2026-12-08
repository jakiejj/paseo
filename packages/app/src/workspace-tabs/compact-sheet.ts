import { getWorkspacePanelAttributes } from "@/panels/panel-instance-attributes";

/** Whether the sheet's tab holds unsaved work, which must never be discarded with the sheet. */
export function isSheetTabModified(workspaceKey: string, tabId: string): boolean {
  return getWorkspacePanelAttributes(workspaceKey, tabId).modified;
}
