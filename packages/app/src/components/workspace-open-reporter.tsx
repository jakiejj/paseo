import { useReportWorkspaceOpen } from "@/hooks/use-report-workspace-open";

// Headless host for the open report, kept out of the root layout so a selection change re-renders
// only this component.
export function WorkspaceOpenReporter() {
  useReportWorkspaceOpen();
  return null;
}
