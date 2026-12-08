// History (docs/jj.md, "History sheet"): the workspace's jj operations, newest first, replacing the
// Checkpoints sheet. Checkpoints are labelled operations; runs of plain snapshots fold into one
// row. Each row restores files to it, undoes it, restores the whole project to it, or shows what
// changed since. The one primary action is Add checkpoint.

import Eraser from "lucide-react-native/icons/eraser";
import FileDiff from "lucide-react-native/icons/file-diff";
import FolderSync from "lucide-react-native/icons/folder-sync";
import RotateCcw from "lucide-react-native/icons/rotate-ccw";
import Undo2 from "lucide-react-native/icons/undo-2";
import { useCallback, useMemo, useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";
import { Text, View, type PressableStateCallbackType } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { SettingsSwitch } from "@/components/settings";
import { Button } from "@/components/ui/button";
import { DropdownMenuItem, DropdownMenuSeparator } from "@/components/ui/dropdown-menu";
import { FormTextInput } from "@/components/ui/form-field";
import { mutedIconColorMapping } from "@/components/ui/icon-color";
import { PressHighlight } from "@/components/ui/press-highlight";
import { useToast } from "@/contexts/toast-context";
import { ICON_SIZE } from "@/styles/theme";
import type { TopicSource } from "@/subscriptions/source";
import { agentsTopic } from "@/subscriptions/topics";
import { confirmDialog } from "@/utils/confirm-dialog";
import { formatTimeAgo } from "@/utils/time";
import { jjRestoreConflict, useJjOpActions, useJjOpLog } from "../hooks";
import {
  groupOperations,
  operationActor,
  summarizeOperation,
  type HistoryRow,
  type OperationSummary,
} from "../model";
import { toRustCallError } from "../source";
import { MutedSpinner } from "../spinner";
import { topicValue, useRustTopic } from "../use-topic";
import type { Operation } from "../wire";
import { JjDiffFiles } from "./diff-files";
import { RowKebab, RowKebabPlaceholder, useRowHover } from "./row-kebab";

type Translate = ReturnType<typeof useTranslation>["t"];
type Scope = "workspace" | "repo";

const NO_PARAMS = {};

/** The row's primary line: the label, else the operation in words ("Commit · Fix flaky test"). */
export function operationTitle(op: Operation, t: Translate): string {
  if (op.label?.trim()) return op.label.trim();
  if (op.kind === "turn") return t("rustV2.jj.history.turn");
  return summaryText(summarizeOperation(op), t);
}

function summaryText(summary: OperationSummary, t: Translate): string {
  if (summary.action === "other") return summary.text ?? "";
  let base: string;
  if ((summary.action === "rebase" || summary.action === "abandon") && summary.count) {
    base = t(`rustV2.jj.history.ops.${summary.action}Count`, { count: summary.count });
  } else {
    base = t(`rustV2.jj.history.ops.${summary.action}`, { name: summary.name, to: summary.to });
  }
  return summary.message ? `${base} · ${summary.message}` : base;
}

interface HistorySheetProps {
  serverId: string;
  workspaceId: string;
  source: TopicSource;
  onClose: () => void;
}

export function HistorySheet({
  serverId,
  workspaceId,
  source,
  onClose,
}: HistorySheetProps): ReactElement {
  const { t } = useTranslation();
  const [diffOf, setDiffOf] = useState<Operation | null>(null);
  const closeDiff = useCallback(() => setDiffOf(null), []);
  const diffInput = useMemo(() => (diffOf ? { from: `op:${diffOf.id}` } : null), [diffOf]);
  const header = useMemo(
    () =>
      diffOf
        ? {
            title: t("rustV2.jj.history.showChanges"),
            subtitle: operationTitle(diffOf, t),
            back: { label: t("rustV2.jj.history.title"), onPress: closeDiff },
          }
        : { title: t("rustV2.jj.history.title") },
    [closeDiff, diffOf, t],
  );
  return (
    <AdaptiveModalSheet visible onClose={onClose} header={header} testID="jj-history-sheet">
      {diffInput ? (
        <JjDiffFiles
          serverId={serverId}
          source={source}
          workspaceId={workspaceId}
          input={diffInput}
        />
      ) : (
        <HistoryList
          serverId={serverId}
          workspaceId={workspaceId}
          source={source}
          onShowChanges={setDiffOf}
        />
      )}
    </AdaptiveModalSheet>
  );
}

function HistoryList({
  serverId,
  workspaceId,
  source,
  onShowChanges,
}: Omit<HistorySheetProps, "onClose"> & { onShowChanges: (op: Operation) => void }) {
  const { t } = useTranslation();
  const toast = useToast();
  const [scope, setScope] = useState<Scope>("workspace");
  const ops = useJjOpLog(serverId, source, workspaceId, scope);
  const actions = useJjOpActions(source, workspaceId);
  const agents = topicValue(useRustTopic(serverId, source, agentsTopic, NO_PARAMS));
  const rows = useMemo(() => groupOperations(ops.data ?? []), [ops.data]);
  const [label, setLabel] = useState("");
  const [labelKey, setLabelKey] = useState(0);

  const fail = useCallback(
    (error: unknown) =>
      toast.error(t("rustV2.jj.history.failed", { message: toRustCallError(error).message })),
    [t, toast],
  );

  const who = useCallback(
    (op: Operation) => {
      const actor = operationActor(op);
      if (actor.kind === "paseo") return t("rustV2.jj.history.paseo");
      if (actor.kind === "user") return actor.name;
      return agents?.get(actor.agentId)?.title || actor.agentId;
    },
    [agents, t],
  );

  const addCheckpoint = useCallback(() => {
    const trimmed = label.trim();
    actions.label.mutate(trimmed ? { label: trimmed } : {}, {
      onSuccess: () => {
        setLabel("");
        setLabelKey((key) => key + 1);
      },
      onError: fail,
    });
  }, [actions.label, fail, label]);

  const restoreFiles = useCallback(
    async (op: Operation) => {
      const confirmed = await confirmDialog({
        title: t("rustV2.jj.history.restoreFilesConfirmTitle"),
        message: t("rustV2.jj.history.restoreFilesConfirmMessage"),
        confirmLabel: t("rustV2.jj.history.restoreFiles"),
      });
      if (!confirmed) return;
      actions.restore.mutate(
        { op_id: op.id, scope: "workspace" },
        { onSuccess: () => toast.show(t("rustV2.jj.history.restored")), onError: fail },
      );
    },
    [actions.restore, fail, t, toast],
  );

  const restoreProject = useCallback(
    async (op: Operation) => {
      const confirmed = await confirmDialog({
        title: t("rustV2.jj.history.restoreProjectConfirmTitle"),
        message: t("rustV2.jj.history.restoreProjectConfirmMessage"),
        confirmLabel: t("rustV2.jj.history.restoreProject"),
        destructive: true,
      });
      if (!confirmed) return;
      const restored = () => toast.show(t("rustV2.jj.history.restored"));
      actions.restore.mutate(
        { op_id: op.id, scope: "repo" },
        {
          onSuccess: restored,
          onError: async (error) => {
            // The daemon refuses when other work moved since; it names it, and the user decides.
            const conflict = jjRestoreConflict(error);
            if (!conflict) {
              fail(error);
              return;
            }
            const names = [...conflict.workspaces, ...conflict.bookmarks].join(", ");
            const force = await confirmDialog({
              title: t("rustV2.jj.history.restoreProjectConfirmTitle"),
              message: t("rustV2.jj.history.restoreProjectRewinds", { names }),
              confirmLabel: t("rustV2.jj.history.restoreProjectForce"),
              destructive: true,
            });
            if (!force) return;
            actions.restore.mutate(
              { op_id: op.id, scope: "repo", force: true },
              { onSuccess: restored, onError: fail },
            );
          },
        },
      );
    },
    [actions.restore, fail, t, toast],
  );

  const undo = useCallback(
    (op: Operation) =>
      actions.revert.mutate(
        { op_id: op.id },
        { onSuccess: () => toast.show(t("rustV2.jj.history.undone")), onError: fail },
      ),
    [actions.revert, fail, t, toast],
  );

  const unlabel = useCallback(
    (op: Operation) => actions.unlabel.mutate(op, { onError: fail }),
    [actions.unlabel, fail],
  );

  const handleScope = useCallback((all: boolean) => setScope(all ? "repo" : "workspace"), []);
  const busy = actions.label.isPending || actions.restore.isPending || actions.revert.isPending;
  const rowActions = useMemo(
    () => ({ restoreFiles, restoreProject, undo, unlabel, showChanges: onShowChanges }),
    [onShowChanges, restoreFiles, restoreProject, undo, unlabel],
  );

  return (
    <View style={styles.body}>
      <View style={styles.createRow}>
        <View style={styles.grow}>
          <FormTextInput
            key={labelKey}
            initialValue=""
            onChangeText={setLabel}
            placeholder={t("rustV2.jj.history.labelPlaceholder")}
            onSubmitEditing={addCheckpoint}
            testID="jj-history-label"
          />
        </View>
        <Button
          onPress={addCheckpoint}
          loading={actions.label.isPending}
          disabled={busy}
          testID="jj-history-add-checkpoint"
        >
          {actions.label.isPending
            ? t("rustV2.jj.history.adding")
            : t("rustV2.jj.history.addCheckpoint")}
        </Button>
      </View>
      <SettingsSwitch
        label={t("rustV2.jj.history.showAll")}
        value={scope === "repo"}
        onValueChange={handleScope}
        testID="jj-history-show-all"
      />
      {ops.isError ? (
        <Text style={styles.meta}>
          {t("rustV2.jj.history.loadFailed", { message: toRustCallError(ops.error).message })}
        </Text>
      ) : null}
      {!ops.data && !ops.isError ? <MutedSpinner /> : null}
      {ops.data && rows.length === 0 ? (
        <Text style={styles.meta}>{t("rustV2.jj.history.empty")}</Text>
      ) : null}
      {rows.length > 0 ? (
        <View style={styles.card}>
          {rows.map((row, index) => (
            <HistoryRowView
              key={row.kind === "op" ? row.op.id : `snapshots-${row.ops[0]?.id ?? index}`}
              row={row}
              isFirst={index === 0}
              showWorkspace={scope === "repo"}
              who={who}
              actions={rowActions}
            />
          ))}
        </View>
      ) : null}
    </View>
  );
}

interface RowActions {
  restoreFiles: (op: Operation) => void;
  restoreProject: (op: Operation) => void;
  undo: (op: Operation) => void;
  unlabel: (op: Operation) => void;
  showChanges: (op: Operation) => void;
}

function HistoryRowView({
  row,
  isFirst,
  showWorkspace,
  who,
  actions,
}: {
  row: HistoryRow;
  isFirst: boolean;
  showWorkspace: boolean;
  who: (op: Operation) => string;
  actions: RowActions;
}): ReactElement {
  if (row.kind === "op") {
    return (
      <OperationRow
        op={row.op}
        isFirst={isFirst}
        showWorkspace={showWorkspace}
        who={who}
        actions={actions}
      />
    );
  }
  return (
    <SnapshotGroup
      ops={row.ops}
      isFirst={isFirst}
      showWorkspace={showWorkspace}
      who={who}
      actions={actions}
    />
  );
}

/** "5 snapshots", expanding in place to each one. */
function SnapshotGroup({
  ops,
  isFirst,
  showWorkspace,
  who,
  actions,
}: {
  ops: Operation[];
  isFirst: boolean;
  showWorkspace: boolean;
  who: (op: Operation) => string;
  actions: RowActions;
}): ReactElement {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);
  const toggle = useCallback(() => setExpanded((open) => !open), []);
  const newest = ops[0];
  const accessibilityState = useMemo(() => ({ expanded }), [expanded]);
  const rowStyle = useCallback(
    ({ hovered }: PressableStateCallbackType & { hovered?: boolean }) => [
      styles.row,
      !isFirst && styles.rowBorder,
      hovered && styles.rowHovered,
    ],
    [isFirst],
  );
  return (
    <View>
      <PressHighlight
        accessibilityRole="button"
        accessibilityState={accessibilityState}
        onPress={toggle}
        style={rowStyle}
        highlightStyle={styles.rowPressed}
        testID={`jj-history-snapshots-${newest?.id ?? ""}`}
      >
        <View style={styles.grow}>
          <Text style={styles.titleMuted} numberOfLines={1}>
            {t("rustV2.jj.history.snapshots", { count: ops.length })}
          </Text>
          {newest ? (
            <Text style={styles.meta} numberOfLines={1}>
              {formatTimeAgo(new Date(newest.at))}
            </Text>
          ) : null}
        </View>
        <RowKebabPlaceholder />
      </PressHighlight>
      {expanded
        ? ops.map((op) => (
            <OperationRow
              key={op.id}
              op={op}
              isFirst={false}
              nested
              showWorkspace={showWorkspace}
              who={who}
              actions={actions}
            />
          ))
        : null}
    </View>
  );
}

const ThemedRestore = withUnistyles(RotateCcw);
const ThemedUndo = withUnistyles(Undo2);
const ThemedProject = withUnistyles(FolderSync);
const ThemedDiff = withUnistyles(FileDiff);
const ThemedEraser = withUnistyles(Eraser);
const restoreIcon = <ThemedRestore size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const undoIcon = <ThemedUndo size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const projectIcon = <ThemedProject size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const diffIcon = <ThemedDiff size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const eraserIcon = <ThemedEraser size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;

function OperationRow({
  op,
  isFirst,
  nested = false,
  showWorkspace,
  who,
  actions,
}: {
  op: Operation;
  isFirst: boolean;
  nested?: boolean;
  showWorkspace: boolean;
  who: (op: Operation) => string;
  actions: RowActions;
}): ReactElement {
  const { t } = useTranslation();
  const hover = useRowHover();
  const meta = [who(op), formatTimeAgo(new Date(op.at))];
  if (showWorkspace && op.workspace_name) meta.push(op.workspace_name);
  const select = useMemo(
    () => ({
      restoreFiles: () => actions.restoreFiles(op),
      undo: () => actions.undo(op),
      restoreProject: () => actions.restoreProject(op),
      showChanges: () => actions.showChanges(op),
      unlabel: () => actions.unlabel(op),
    }),
    [actions, op],
  );
  return (
    <View
      style={[styles.row, !isFirst && styles.rowBorder, nested && styles.nested]}
      {...hover.handlers}
      testID={`jj-history-op-${op.short_id}`}
    >
      <View style={styles.grow}>
        <Text style={styles.title} numberOfLines={1}>
          {operationTitle(op, t)}
        </Text>
        <Text style={styles.meta} numberOfLines={1}>
          {meta.join(" · ")}
        </Text>
      </View>
      <RowKebab
        rowHovered={hover.hovered}
        accessibilityLabel={t("rustV2.jj.history.actionsLabel")}
        width={240}
        testID={`jj-history-kebab-${op.short_id}`}
      >
        <DropdownMenuItem leading={restoreIcon} onSelect={select.restoreFiles}>
          {t("rustV2.jj.history.restoreFiles")}
        </DropdownMenuItem>
        <DropdownMenuItem leading={undoIcon} onSelect={select.undo}>
          {t("rustV2.jj.history.undo")}
        </DropdownMenuItem>
        <DropdownMenuItem leading={diffIcon} onSelect={select.showChanges}>
          {t("rustV2.jj.history.showChanges")}
        </DropdownMenuItem>
        {op.label ? (
          <DropdownMenuItem leading={eraserIcon} onSelect={select.unlabel}>
            {t("rustV2.jj.history.removeLabel")}
          </DropdownMenuItem>
        ) : null}
        <DropdownMenuSeparator />
        <DropdownMenuItem leading={projectIcon} destructive onSelect={select.restoreProject}>
          {t("rustV2.jj.history.restoreProject")}
        </DropdownMenuItem>
      </RowKebab>
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  body: {
    gap: theme.spacing[3],
  },
  createRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  grow: {
    flex: 1,
    minWidth: 0,
  },
  card: {
    backgroundColor: theme.colors.surface1,
    borderRadius: theme.borderRadius.lg,
    borderWidth: 1,
    borderColor: theme.colors.border,
    overflow: "hidden",
  },
  row: {
    position: "relative",
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    minHeight: 52,
    paddingVertical: theme.spacing[2],
    paddingHorizontal: theme.spacing[3],
  },
  rowBorder: {
    borderTopWidth: 1,
    borderTopColor: theme.colors.border,
  },
  rowHovered: {
    backgroundColor: theme.colors.surface2,
  },
  rowPressed: {
    backgroundColor: theme.colors.surface3,
  },
  nested: {
    paddingLeft: theme.spacing[6],
  },
  title: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
  titleMuted: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.base,
  },
  meta: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
}));
