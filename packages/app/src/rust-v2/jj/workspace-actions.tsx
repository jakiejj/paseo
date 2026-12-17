// The workspace header's actions split button on jj (docs/jj.md, "App views"): Commit, Push, Fetch
// and Rebase onto trunk, plus the shared Archive. The primary action follows the workspace's state:
// Commit with changed files, else Rebase when trunk moved, else Push when there is work to publish.

import { useCallback, useMemo, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { useToast } from "@/contexts/toast-context";
import type { GitAction, GitActionId, GitActions } from "@/git/policy";
import type { ActionStatus } from "@/components/ui/dropdown-menu";
import { GIT_ACTION_ICONS } from "@/git/action-icons";
import { useJjChangeActions, useJjGitActions, useJjStatus } from "../hooks";
import { hasPushableWork, isBehindTrunk, primaryWorkspaceAction } from "../model";
import { toRustCallError, useRustSource } from "../source";
import { topicValue } from "../use-topic";
import { CommitSheet } from "./commit-sheet";

function statusOf(mutation: { isPending: boolean; isSuccess: boolean }): ActionStatus {
  if (mutation.isPending) return "pending";
  return mutation.isSuccess ? "success" : "idle";
}

export function useJjWorkspaceActions(
  serverId: string,
  workspaceId: string,
  archive: GitAction | null,
): { actions: GitActions; sheet: ReactNode } {
  const { t } = useTranslation();
  const toast = useToast();
  const source = useRustSource(serverId);
  const status = topicValue(useJjStatus(serverId, source, workspaceId));
  const git = useJjGitActions(source, workspaceId);
  const { rebase } = useJjChangeActions(source, workspaceId);
  const [committing, setCommitting] = useState(false);
  const closeCommit = useCallback(() => setCommitting(false), []);

  const fail = useCallback(
    (error: unknown) =>
      toast.error(t("rustV2.jj.panel.failed", { message: toRustCallError(error).message })),
    [t, toast],
  );
  const push = useCallback(
    () =>
      git.push.mutate(
        {},
        {
          onSuccess: (pushed) =>
            toast.show(t("rustV2.jj.actions.pushed", { bookmark: pushed.bookmark })),
          onError: fail,
        },
      ),
    [fail, git.push, t, toast],
  );
  const fetch = useCallback(
    () =>
      git.fetch.mutate(
        {},
        { onSuccess: () => toast.show(t("rustV2.jj.actions.fetched")), onError: fail },
      ),
    [fail, git.fetch, t, toast],
  );
  const rebaseOntoTrunk = useCallback(
    () =>
      rebase.mutate(
        {},
        { onSuccess: () => toast.show(t("rustV2.jj.actions.rebased")), onError: fail },
      ),
    [fail, rebase, t, toast],
  );
  const openCommit = useCallback(() => setCommitting(true), []);

  const hasFiles = (status?.files.length ?? 0) > 0;
  const behind = status ? isBehindTrunk(status) : false;
  const pushable = status ? hasPushableWork(status) : false;

  const actions = useMemo<GitActions>(() => {
    const action = (
      id: GitActionId,
      fields: Pick<
        GitAction,
        "label" | "pendingLabel" | "disabled" | "status" | "icon" | "handler"
      >,
    ): GitAction => ({ id, successLabel: fields.label, startsGroup: false, ...fields });
    const commit = action("commit", {
      label: t("rustV2.jj.actions.commit"),
      pendingLabel: t("rustV2.jj.commit.submitting"),
      disabled: !status || !hasFiles,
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
      disabled: !pushable || git.push.isPending,
      status: statusOf(git.push),
      icon: GIT_ACTION_ICONS.push,
      handler: push,
    });
    const fetchAction = action("pull", {
      label: t("rustV2.jj.actions.fetch"),
      pendingLabel: t("rustV2.jj.actions.fetching"),
      disabled: !status || git.fetch.isPending,
      status: statusOf(git.fetch),
      icon: GIT_ACTION_ICONS.pull,
      handler: fetch,
    });
    const rebaseAction = action("merge-from-base", {
      label: t("rustV2.jj.actions.rebase"),
      pendingLabel: t("rustV2.jj.actions.rebasing"),
      disabled: !behind || rebase.isPending,
      status: statusOf(rebase),
      icon: GIT_ACTION_ICONS.mergeFromBase,
      handler: rebaseOntoTrunk,
    });

    const primaryKind = status ? primaryWorkspaceAction(status) : "commit";
    const primary = { commit, rebase: rebaseAction, push: pushAction }[primaryKind];
    const menu = [commit, pushAction, fetchAction, rebaseAction];
    if (archive) menu.push({ ...archive, startsGroup: true });
    return { primary, secondary: [], menu };
  }, [
    archive,
    behind,
    fetch,
    git.fetch,
    git.push,
    hasFiles,
    openCommit,
    push,
    pushable,
    rebase,
    rebaseOntoTrunk,
    status,
    t,
  ]);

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
  return { actions, sheet };
}
