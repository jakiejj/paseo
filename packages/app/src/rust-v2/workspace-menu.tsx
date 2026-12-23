import { recordFeatureUse } from "@/feature-usage";
// The Rust daemon's workspace actions in the workspace header menu: History, Pull request
// (host capability `github`), Threads (with an unread dot for `thread_post` attention) and Move to
// host (when the cluster has another host). Each opens a sheet that the menu's owner renders.

import ArrowRightLeft from "lucide-react-native/icons/arrow-right-left";
import GitPullRequest from "lucide-react-native/icons/git-pull-request";
import History from "lucide-react-native/icons/rotate-ccw-clock";
import MessagesSquare from "lucide-react-native/icons/messages-square";
import { useCallback, useEffect, useMemo, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { withUnistyles } from "react-native-unistyles";
import { DropdownMenuItem, DropdownMenuSeparator } from "@/components/ui/dropdown-menu";
import { useKeyedState } from "@/hooks/use-keyed-state";
import type { Theme } from "@/styles/theme";
import { useClusterHosts, useRustHostCapabilities, useThreads } from "./hooks";
import { HistorySheet } from "./jj/history-sheet";
import { threadsForWorkspace } from "./model";
import { MoveWorkspaceSheet } from "./move-workspace-sheet";
import { PullRequestSheet } from "./pull-request-sheet";
import { useRustSource } from "./source";
import { localThreadId, ThreadsSheet, useUnreadThreads } from "./threads-sheet";

type RustWorkspaceSheet = "history" | "pr" | "threads" | "move";

const mutedColor = (theme: Theme) => ({ color: theme.colors.foregroundMuted });
const ThemedHistory = withUnistyles(History);
const ThemedPullRequest = withUnistyles(GitPullRequest);
const ThemedThreads = withUnistyles(MessagesSquare);
const ThemedMove = withUnistyles(ArrowRightLeft);
const HISTORY_ICON = <ThemedHistory size={16} uniProps={mutedColor} />;
const PR_ICON = <ThemedPullRequest size={16} uniProps={mutedColor} />;
const THREADS_ICON = <ThemedThreads size={16} uniProps={mutedColor} />;
const MOVE_ICON = <ThemedMove size={16} uniProps={mutedColor} />;

export interface RustWorkspaceMenu {
  /** Menu rows, ending in a separator; null on the TypeScript daemon. */
  rows: ReactNode;
  /** The open sheet; render it outside the menu content. */
  sheet: ReactNode;
}

export function useRustWorkspaceMenu(
  serverId: string | null | undefined,
  workspaceId: string | null | undefined,
): RustWorkspaceMenu {
  const { t } = useTranslation();
  const host = serverId ?? "";
  const workspace = workspaceId ?? "";
  const source = useRustSource(host);
  const enabled = Boolean(source && workspace);
  const capabilities = useRustHostCapabilities(host, enabled ? source : null);
  const clusterHosts = useClusterHosts(host, enabled);
  const threads = useThreads(host, source, enabled);
  const unread = useUnreadThreads(host, source, enabled);
  // The header stays mounted across workspaces; an open sheet belongs to the one it acts on.
  const [open, setOpen] = useKeyedState<RustWorkspaceSheet | null>(`${host}:${workspace}`, null);
  useEffect(() => {
    if (open) recordFeatureUse("workspace.menu.open");
  }, [open]);
  const close = useCallback(() => setOpen(null), [setOpen]);
  const openHistory = useCallback(() => setOpen("history"), [setOpen]);
  const openPullRequest = useCallback(() => setOpen("pr"), [setOpen]);
  const openThreads = useCallback(() => setOpen("threads"), [setOpen]);
  const openMove = useCallback(() => setOpen("move"), [setOpen]);

  const hasUnread = useMemo(
    () =>
      threadsForWorkspace(threads, workspace).some((thread) =>
        unread.has(localThreadId(thread.id)),
      ),
    [threads, unread, workspace],
  );
  const canMove = (clusterHosts.data?.length ?? 0) > 0;

  if (!source || !enabled) return { rows: null, sheet: null };

  const rows = (
    <>
      <DropdownMenuItem
        testID="workspace-header-rust-history"
        leading={HISTORY_ICON}
        onSelect={openHistory}
      >
        {t("rustV2.jj.history.menu")}
      </DropdownMenuItem>
      {capabilities.github ? (
        <DropdownMenuItem
          testID="workspace-header-rust-pull-request"
          leading={PR_ICON}
          onSelect={openPullRequest}
        >
          {t("rustV2.pr.menu")}
        </DropdownMenuItem>
      ) : null}
      <DropdownMenuItem
        testID="workspace-header-rust-threads"
        leading={THREADS_ICON}
        onSelect={openThreads}
        description={hasUnread ? t("rustV2.threads.unread") : undefined}
      >
        {t("rustV2.threads.menu")}
      </DropdownMenuItem>
      {canMove ? (
        <DropdownMenuItem
          testID="workspace-header-rust-move"
          leading={MOVE_ICON}
          onSelect={openMove}
        >
          {t("rustV2.move.menu")}
        </DropdownMenuItem>
      ) : null}
      <DropdownMenuSeparator />
    </>
  );

  const sheetProps = { serverId: host, workspaceId: workspace, source, onClose: close };
  let sheet: ReactNode = null;
  if (open === "history") sheet = <HistorySheet {...sheetProps} />;
  if (open === "pr") sheet = <PullRequestSheet {...sheetProps} />;
  if (open === "threads") sheet = <ThreadsSheet {...sheetProps} />;
  if (open === "move") sheet = <MoveWorkspaceSheet {...sheetProps} />;
  return { rows, sheet };
}
