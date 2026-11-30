import { useEffect, useMemo, useReducer, useState } from "react";
import { useTranslation } from "react-i18next";
import { useSidebarCallouts } from "@/contexts/sidebar-callout-context";
import { useStableEvent } from "@/hooks/use-stable-event";
import { useHostRuntimeClient } from "@/runtime/host-runtime";
import { useActiveWorkspaceSelection } from "@/stores/navigation-active-workspace-store";
import { useWorkspaceFields } from "@/stores/session-store-hooks";
import { getRustHostClient, type UntrustedProject, useRustHostFeature } from "./client";
import { ConfirmSheet, ConfirmSheetList } from "./confirm-sheet";
import {
  IDLE_TRUST_FLOW,
  isTrustConflict,
  isTrustSectionKey,
  planProjectTrust,
  projectNameFromPath,
  reduceTrustFlow,
  selectUntrustedProjectPath,
  trustFlowForPath,
} from "./project-trust-model";

/**
 * Shows a sidebar callout while the active workspace's project has `project_untrusted` attention
 * on a Rust host: its repo-file setup, scripts and MCP servers are skipped until trusted.
 */
export function ProjectTrustCalloutSource() {
  const { t } = useTranslation();
  const selection = useActiveWorkspaceSelection();
  const serverId = selection?.serverId ?? "";
  const workspaceId = selection?.workspaceId ?? "";
  const supported = useRustHostFeature(serverId, "projectTrust");
  const daemonClient = useHostRuntimeClient(serverId);
  const client = useMemo(
    () => (supported ? getRustHostClient(daemonClient) : null),
    [daemonClient, supported],
  );
  const projectRootPath = useWorkspaceFields(
    selection?.serverId ?? null,
    selection?.workspaceId ?? null,
    (workspace) => workspace.projectRootPath,
  );
  const [untrusted, setUntrusted] = useState<UntrustedProject[]>([]);
  const [state, dispatch] = useReducer(reduceTrustFlow, IDLE_TRUST_FLOW);
  const callouts = useSidebarCallouts();

  useEffect(() => {
    setUntrusted([]);
    if (!client) {
      return;
    }
    return client.observeUntrustedProjects(setUntrusted);
  }, [client]);

  const path = selectUntrustedProjectPath(untrusted, {
    workspaceId,
    projectRootPath: projectRootPath ?? "",
  });
  const flow = trustFlowForPath(state, path);
  const pending = flow.kind === "reviewing" || flow.kind === "trusting";

  // Reading the status and trusting are two steps: the sheet shows what the status listed, and the
  // trust carries the hash it was read at.
  const review = useStableEvent(async (reviewPath: string, changed: boolean) => {
    if (!client) return;
    dispatch({ type: "review", path: reviewPath, changed });
    try {
      const plan = planProjectTrust(await client.getProjectTrustStatus(reviewPath));
      dispatch({ type: "reviewed", path: reviewPath, plan });
    } catch {
      dispatch({ type: "failed", path: reviewPath });
    }
  });
  const trust = useStableEvent(async () => {
    if (!client || flow.kind !== "confirming") return;
    const { path: trustPath, review: confirmed } = flow;
    dispatch({ type: "trust" });
    try {
      await client.trustProject(trustPath, confirmed.hash);
      dispatch({ type: "trusted", path: trustPath });
    } catch (cause) {
      if (isTrustConflict(cause)) {
        await review(trustPath, true);
        return;
      }
      dispatch({ type: "failed", path: trustPath });
    }
  });
  const handleConfirm = useStableEvent(() => {
    void trust();
  });
  const handleCancel = useStableEvent(() => dispatch({ type: "cancel" }));
  const handleTrust = useStableEvent(() => {
    if (path) void review(path, false);
  });

  const notice = flow.kind === "idle" ? flow.notice : null;
  useEffect(() => {
    if (!path) {
      return;
    }
    let description = t("rustHost.trust.description");
    if (notice === "failed") {
      description = t("rustHost.trust.failed");
    } else if (notice === "nothing") {
      description = t("rustHost.trust.nothingToTrust");
    }
    const id = `project-untrusted:${serverId}:${path}`;
    return callouts.show({
      id,
      priority: 150,
      variant: notice === "failed" ? "error" : "default",
      title: t("rustHost.trust.title"),
      description,
      actions: [
        {
          label: t("rustHost.trust.action"),
          onPress: handleTrust,
          variant: "primary",
          disabled: pending,
          testID: "project-trust-callout-action",
        },
      ],
      testID: "project-trust-callout",
    });
  }, [callouts, handleTrust, notice, path, pending, serverId, t]);

  if (flow.kind !== "confirming" && flow.kind !== "trusting") {
    return null;
  }
  return (
    <ConfirmSheet
      title={t("rustHost.trust.confirmTitle", { name: projectNameFromPath(flow.path) })}
      message={flow.changed ? t("rustHost.trust.changed") : t("rustHost.trust.confirmMessage")}
      confirmLabel={t("rustHost.trust.confirm")}
      pending={flow.kind === "trusting"}
      onConfirm={handleConfirm}
      onCancel={handleCancel}
      testID="project-trust-confirm"
    >
      <ConfirmSheetList
        items={flow.review.sections.map((section) =>
          isTrustSectionKey(section) ? t(`rustHost.trust.sections.${section}`) : section,
        )}
      />
    </ConfirmSheet>
  );
}
