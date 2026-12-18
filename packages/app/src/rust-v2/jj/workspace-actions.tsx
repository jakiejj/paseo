// The workspace header's actions split button on jj (docs/jj.md, "App views"): Commit, Push, Fetch
// and Rebase onto trunk, plus the shared Archive. The primary action follows the workspace's state:
// Commit with changed files, else Rebase when trunk moved, else Push when there is work to publish.

import { useCallback, useEffect, useEffectEvent, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { queryClient } from "@/data/query-client";
import { useToast } from "@/contexts/toast-context";
import type { GitAction, GitActionId, GitActions } from "@/git/policy";
import { runWithActionStatus, useCheckoutGitActionsStore } from "@/git/actions-store";
import { GIT_ACTION_ICONS } from "@/git/action-icons";
import { useJjChangeActions, useJjGitActions, useJjStatus } from "../hooks";
import { workspaceActionPolicy } from "../model";
import { toRustCallError, useRustSource } from "../source";
import { jjStatusTopic } from "../topics";
import { topicValue, useRustTopic } from "../use-topic";
import { CommitSheet } from "./commit-sheet";

function useWorkspaceActionStatus(serverId: string, workspaceId: string) {
  const source = useRustSource(serverId);
  const [menuOpen, onMenuOpenChange] = useState(false);
  const header = useJjStatus(serverId, source, workspaceId);
  // A distinct topic key gets a disk snapshot on open without restarting the header or changes panel.
  const menuState = useRustTopic(
    serverId,
    source,
    jjStatusTopic,
    menuOpen ? { workspace_id: workspaceId, include_remotes: true } : null,
  );
  const state = menuOpen ? menuState : header;
  const status = topicValue(state) ?? topicValue(header);
  const ready = state.status === "live" && !state.value.stale;
  const autoFetch = menuOpen && ready && status?.action_remotes?.fetch === true;
  return { source, status, ready, autoFetch, onMenuOpenChange };
}

const FETCH_COOLDOWN_MS = 60_000;

function useRepositoryFetch(
  repositoryKey: string,
  autoFetch: boolean,
  fetchRemote: ReturnType<typeof useJjGitActions>["fetch"]["mutateAsync"],
) {
  const { t } = useTranslation();
  const toast = useToast();
  const status = useCheckoutGitActionsStore(
    (state) => state.statusByCheckout[repositoryKey]?.pull ?? "idle",
  );
  const cacheKey = ["jj-last-fetch", repositoryKey];

  function run(manual: boolean) {
    void runWithActionStatus(repositoryKey, "pull", async () => {
      await fetchRemote({});
      queryClient.setQueryData(cacheKey, Date.now());
      if (manual) toast.show(t("rustV2.jj.actions.fetched"), { variant: "success" });
    }).catch((error: unknown) =>
      toast.error(t("rustV2.jj.panel.failed", { message: toRustCallError(error).message })),
    );
  }

  const fetchIfStale = useEffectEvent(() => {
    const last = queryClient.getQueryData<number>(cacheKey);
    if (status === "pending" || (last !== undefined && Date.now() - last < FETCH_COOLDOWN_MS))
      return;
    run(false);
  });
  useEffect(() => {
    if (autoFetch) fetchIfStale();
  }, [autoFetch, repositoryKey]);
  return { status, handler: () => run(true) };
}

export function useJjWorkspaceActions(
  serverId: string,
  workspaceId: string,
  archive: GitAction | null,
  projectId?: string | null,
): { actions: GitActions; sheet: ReactNode; onMenuOpenChange: (open: boolean) => void } {
  const { t } = useTranslation();
  const toast = useToast();
  const { source, status, ready, autoFetch, onMenuOpenChange } = useWorkspaceActionStatus(
    serverId,
    workspaceId,
  );
  const git = useJjGitActions(source, workspaceId);
  const { rebase } = useJjChangeActions(source, workspaceId);
  const [committing, setCommitting] = useState(false);
  const closeCommit = useCallback(() => setCommitting(false), []);

  // jj.status refreshes the workspace. Share feedback without invalidating Git queries
  // or joining a Git operation running on the same checkout.
  const key = JSON.stringify(["jj", serverId, workspaceId]);
  const statuses = useCheckoutGitActionsStore((state) => state.statusByCheckout[key]);
  function command(id: "push" | "merge-from-base", run: () => Promise<void>) {
    return {
      status: statuses?.[id] ?? "idle",
      handler: () => {
        void runWithActionStatus(key, id, run).catch((error: unknown) =>
          toast.error(t("rustV2.jj.panel.failed", { message: toRustCallError(error).message })),
        );
      },
    };
  }

  const push = command("push", async () => {
    const pushed = await git.push.mutateAsync({});
    toast.show(t("rustV2.jj.actions.pushed", { bookmark: pushed.bookmark }), {
      variant: "success",
    });
  });
  const fetch = useRepositoryFetch(
    JSON.stringify(["jj-fetch", serverId, projectId ?? workspaceId]),
    autoFetch,
    git.fetch.mutateAsync,
  );
  const rebaseOntoTrunk = command("merge-from-base", async () => {
    await rebase.mutateAsync({});
    toast.show(t("rustV2.jj.actions.rebased"), { variant: "success" });
  });
  const openCommit = useCallback(() => setCommitting(true), []);

  const policy = workspaceActionPolicy(status);

  const action = (
    id: GitActionId,
    fields: Pick<GitAction, "label" | "pendingLabel" | "disabled" | "status" | "icon" | "handler">,
  ): GitAction => ({ id, successLabel: fields.label, startsGroup: false, ...fields });
  const commit = action("commit", {
    label: t("rustV2.jj.actions.commit"),
    pendingLabel: t("rustV2.jj.commit.submitting"),
    disabled: !ready || !policy.commit,
    status: "idle",
    icon: GIT_ACTION_ICONS.commit,
    handler: openCommit,
  });
  const destination = status?.push_bookmark ?? status?.bookmark?.name;
  const pushAction = action("push", {
    label: destination
      ? t("rustV2.jj.actions.pushTo", { bookmark: destination })
      : t("rustV2.jj.actions.push"),
    pendingLabel: t("rustV2.jj.actions.pushing"),
    disabled: !ready || !policy.push || push.status === "pending",
    ...push,
    icon: GIT_ACTION_ICONS.push,
  });
  const fetchAction = action("pull", {
    label: t("rustV2.jj.actions.fetch"),
    pendingLabel: t("rustV2.jj.actions.fetching"),
    disabled: !ready || !policy.fetch || fetch.status === "pending",
    ...fetch,
    icon: GIT_ACTION_ICONS.pull,
  });
  const rebaseAction = action("merge-from-base", {
    label: t("rustV2.jj.actions.rebase"),
    pendingLabel: t("rustV2.jj.actions.rebasing"),
    disabled: !ready || !policy.rebase || rebaseOntoTrunk.status === "pending",
    ...rebaseOntoTrunk,
    icon: GIT_ACTION_ICONS.mergeFromBase,
  });

  const primary = { commit, rebase: rebaseAction, push: pushAction }[policy.primary];
  const menu = [commit, pushAction, fetchAction, rebaseAction];
  if (archive) menu.push({ ...archive, startsGroup: true });
  const actions: GitActions = { primary, secondary: [], menu };

  const sheet =
    committing && source && status ? (
      <CommitSheet
        serverId={serverId}
        source={source}
        workspaceId={workspaceId}
        files={status.files}
        initialMessage={status.working_copy.description}
        onClose={closeCommit}
      />
    ) : null;
  return { actions, sheet, onMenuOpenChange };
}
