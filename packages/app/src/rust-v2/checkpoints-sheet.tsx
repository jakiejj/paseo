// Checkpoints of a workspace (V3): save, list, restore, delete and compare against one.

import { useCallback, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { ScrollView, Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { Button } from "@/components/ui/button";
import { FormTextInput } from "@/components/ui/form-field";
import { LoadingSpinner } from "@/components/ui/loading-spinner";
import { useToast } from "@/contexts/toast-context";
import type { TopicSource } from "@/subscriptions/source";
import { confirmDialog } from "@/utils/confirm-dialog";
import { formatTimeAgo } from "@/utils/time";
import {
  useCheckpointActions,
  useCheckpointDiff,
  useCheckpoints,
  useWorkspaceAgents,
} from "./hooks";
import { checkpointAuthor } from "./model";
import { toRustCallError } from "./source";
import { restoreConflictSchema, type Checkpoint, type DiffFile } from "./wire";

interface CheckpointsSheetProps {
  serverId: string;
  workspaceId: string;
  source: TopicSource;
  onClose: () => void;
}

export function CheckpointsSheet({ serverId, workspaceId, source, onClose }: CheckpointsSheetProps) {
  const { t } = useTranslation();
  const [diffOf, setDiffOf] = useState<Checkpoint | null>(null);
  const closeDiff = useCallback(() => setDiffOf(null), []);
  const header = useMemo(
    () =>
      diffOf
        ? {
            title: t("rustV2.checkpoints.diffTitle"),
            subtitle: checkpointTitle(diffOf, t),
            back: { label: t("rustV2.checkpoints.title"), onPress: closeDiff },
          }
        : { title: t("rustV2.checkpoints.title") },
    [closeDiff, diffOf, t],
  );
  return (
    <AdaptiveModalSheet
      visible
      onClose={onClose}
      header={header}
      testID="rust-checkpoints-sheet"
    >
      {diffOf ? (
        <CheckpointDiff
          serverId={serverId}
          workspaceId={workspaceId}
          source={source}
          checkpoint={diffOf}
        />
      ) : (
        <CheckpointList
          serverId={serverId}
          workspaceId={workspaceId}
          source={source}
          onCompare={setDiffOf}
        />
      )}
    </AdaptiveModalSheet>
  );
}

type Translate = ReturnType<typeof useTranslation>["t"];

function checkpointTitle(checkpoint: Checkpoint, t: Translate): string {
  return checkpoint.label?.trim() || t("rustV2.checkpoints.unlabeled");
}

function CheckpointList({
  serverId,
  workspaceId,
  source,
  onCompare,
}: Omit<CheckpointsSheetProps, "onClose"> & { onCompare: (checkpoint: Checkpoint) => void }) {
  const { t } = useTranslation();
  const toast = useToast();
  const checkpoints = useCheckpoints(serverId, source, workspaceId);
  const actions = useCheckpointActions(serverId, source, workspaceId);
  const agents = useWorkspaceAgents(serverId, source, workspaceId);
  const callerName = source.callerName?.() ?? null;
  const authorOf = useCallback(
    (checkpoint: Checkpoint) => {
      const author = checkpointAuthor(checkpoint.created_by, callerName);
      if (author.kind === "you") return t("rustV2.threads.you");
      if (author.kind === "name") return author.name;
      return agents.find((agent) => agent.id === author.ref.id)?.title || author.ref.id;
    },
    [agents, callerName, t],
  );
  const [label, setLabel] = useState("");
  const [labelKey, setLabelKey] = useState(0);
  const busy = actions.create.isPending || actions.remove.isPending || actions.restore.isPending;

  const fail = useCallback(
    (error: unknown) => {
      toast.error(t("rustV2.checkpoints.failed", { message: toRustCallError(error).message }));
    },
    [t, toast],
  );

  const handleCreate = useCallback(() => {
    actions.create.mutate(label, {
      onSuccess: () => {
        setLabel("");
        setLabelKey((key) => key + 1);
      },
      onError: fail,
    });
  }, [actions.create, fail, label]);

  const handleRestore = useCallback(
    async (checkpoint: Checkpoint) => {
      const names = agents.map((agent) => agent.title).join(", ");
      const confirmed = await confirmDialog({
        title: t("rustV2.checkpoints.restoreConfirmTitle"),
        message: names
          ? `${t("rustV2.checkpoints.restoreConfirmMessage")}\n\n${t("rustV2.checkpoints.restoreConfirmAgents", { agents: names })}`
          : t("rustV2.checkpoints.restoreConfirmMessage"),
        confirmLabel: t("rustV2.checkpoints.restore"),
      });
      if (!confirmed) return;
      actions.restore.mutate(checkpoint, {
        onSuccess: () => toast.show(t("rustV2.checkpoints.restored")),
        onError: (error) => {
          const failure = toRustCallError(error);
          const conflict = restoreConflictSchema.safeParse(failure.data);
          if (failure.code === "conflict" && conflict.success) {
            const running = conflict.data.agents
              .map((id) => agents.find((agent) => agent.id === id)?.title ?? id)
              .join(", ");
            toast.error(t("rustV2.checkpoints.restoreConflict", { agents: running }));
            return;
          }
          fail(error);
        },
      });
    },
    [actions.restore, agents, fail, t, toast],
  );

  const handleDelete = useCallback(
    async (checkpoint: Checkpoint) => {
      const confirmed = await confirmDialog({
        title: t("rustV2.checkpoints.deleteConfirmTitle"),
        message: t("rustV2.checkpoints.deleteConfirmMessage"),
        confirmLabel: t("rustV2.checkpoints.delete"),
        destructive: true,
      });
      if (!confirmed) return;
      actions.remove.mutate(checkpoint, { onError: fail });
    },
    [actions.remove, fail, t],
  );

  return (
    <View style={styles.body}>
      <Text style={styles.description}>{t("rustV2.checkpoints.description")}</Text>
      <View style={styles.createRow}>
        <View style={styles.grow}>
          <FormTextInput
            key={labelKey}
            initialValue=""
            onChangeText={setLabel}
            placeholder={t("rustV2.checkpoints.labelPlaceholder")}
            onSubmitEditing={handleCreate}
            testID="rust-checkpoint-label"
          />
        </View>
        <Button
          onPress={handleCreate}
          loading={actions.create.isPending}
          disabled={busy}
          testID="rust-checkpoint-create"
        >
          {actions.create.isPending
            ? t("rustV2.checkpoints.creating")
            : t("rustV2.checkpoints.create")}
        </Button>
      </View>
      {checkpoints.isLoading ? <LoadingSpinner /> : null}
      {checkpoints.isError ? (
        <Text style={styles.meta}>{t("rustV2.checkpoints.loadFailed")}</Text>
      ) : null}
      {checkpoints.data && checkpoints.data.length === 0 ? (
        <Text style={styles.meta}>{t("rustV2.checkpoints.empty")}</Text>
      ) : null}
      {(checkpoints.data ?? []).map((checkpoint) => (
        <CheckpointRow
          key={checkpoint.id}
          checkpoint={checkpoint}
          author={authorOf(checkpoint)}
          busy={busy}
          restoring={actions.restore.isPending && actions.restore.variables?.id === checkpoint.id}
          onCompare={onCompare}
          onRestore={handleRestore}
          onDelete={handleDelete}
        />
      ))}
    </View>
  );
}

interface CheckpointRowProps {
  checkpoint: Checkpoint;
  /** Who saved it: "You", the agent's title, or another client's name. */
  author: string;
  busy: boolean;
  restoring: boolean;
  onCompare: (checkpoint: Checkpoint) => void;
  onRestore: (checkpoint: Checkpoint) => void;
  onDelete: (checkpoint: Checkpoint) => void;
}

function CheckpointRow({
  checkpoint,
  author,
  busy,
  restoring,
  onCompare,
  onRestore,
  onDelete,
}: CheckpointRowProps) {
  const { t } = useTranslation();
  const handleCompare = useCallback(() => onCompare(checkpoint), [checkpoint, onCompare]);
  const handleRestore = useCallback(() => onRestore(checkpoint), [checkpoint, onRestore]);
  const handleDelete = useCallback(() => onDelete(checkpoint), [checkpoint, onDelete]);
  return (
    <View style={styles.row} testID={`rust-checkpoint-${checkpoint.id}`}>
      <View style={styles.grow}>
        <Text style={styles.rowTitle} numberOfLines={1}>
          {checkpointTitle(checkpoint, t)}
        </Text>
        <Text style={styles.meta} numberOfLines={1}>
          {`${formatTimeAgo(new Date(checkpoint.created_at))} · ${t("rustV2.checkpoints.createdBy", { who: author })} · ${checkpoint.commit.slice(0, 7)}`}
        </Text>
      </View>
      <View style={styles.actions}>
        <Button size="sm" variant="ghost" onPress={handleCompare} disabled={busy}>
          {t("rustV2.checkpoints.diff")}
        </Button>
        <Button size="sm" variant="ghost" onPress={handleDelete} disabled={busy}>
          {t("rustV2.checkpoints.delete")}
        </Button>
        <Button
          size="sm"
          variant="outline"
          onPress={handleRestore}
          loading={restoring}
          disabled={busy}
          testID={`rust-checkpoint-restore-${checkpoint.id}`}
        >
          {restoring ? t("rustV2.checkpoints.restoring") : t("rustV2.checkpoints.restore")}
        </Button>
      </View>
    </View>
  );
}

function CheckpointDiff({
  serverId,
  workspaceId,
  source,
  checkpoint,
}: Omit<CheckpointsSheetProps, "onClose"> & { checkpoint: Checkpoint }) {
  const { t } = useTranslation();
  const diff = useCheckpointDiff(serverId, source, workspaceId, checkpoint.id);
  if (diff.isLoading) return <LoadingSpinner />;
  if (diff.isError) {
    return (
      <Text style={styles.meta}>
        {t("rustV2.checkpoints.failed", { message: toRustCallError(diff.error).message })}
      </Text>
    );
  }
  const files = diff.data?.files ?? [];
  if (files.length === 0) return <Text style={styles.meta}>{t("rustV2.checkpoints.diffEmpty")}</Text>;
  return (
    <View style={styles.body}>
      {files.map((file) => (
        <DiffFileView key={`${file.old_path ?? ""}:${file.path}`} file={file} />
      ))}
    </View>
  );
}

function DiffFileView({ file }: { file: DiffFile }) {
  const { t } = useTranslation();
  const path = file.old_path && file.old_path !== file.path ? `${file.old_path} → ${file.path}` : file.path;
  return (
    <View style={styles.file}>
      <View style={styles.fileHeader}>
        <Text style={styles.filePath} numberOfLines={1}>
          {path}
        </Text>
        <Text style={styles.additions}>{`+${file.additions}`}</Text>
        <Text style={styles.deletions}>{`-${file.deletions}`}</Text>
      </View>
      {file.binary ? (
        <Text style={styles.meta}>{t("rustV2.checkpoints.diffBinary")}</Text>
      ) : (
        <ScrollView horizontal>
          <Text selectable style={styles.patch}>
            {file.patch}
          </Text>
        </ScrollView>
      )}
      {file.truncated ? (
        <Text style={styles.meta}>{t("rustV2.checkpoints.diffTruncated")}</Text>
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  body: {
    gap: theme.spacing[3],
  },
  description: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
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
  row: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    paddingVertical: theme.spacing[2],
    borderBottomWidth: theme.borderWidth[1],
    borderBottomColor: theme.colors.border,
  },
  rowTitle: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
  meta: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  actions: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[1],
  },
  file: {
    gap: theme.spacing[1],
    borderWidth: theme.borderWidth[1],
    borderColor: theme.colors.border,
    borderRadius: theme.borderRadius.md,
    padding: theme.spacing[2],
  },
  fileHeader: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  filePath: {
    flex: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.sm,
    fontFamily: theme.fontFamily.mono,
  },
  additions: {
    color: theme.colors.palette.green[500],
    fontSize: theme.fontSize.sm,
  },
  deletions: {
    color: theme.colors.palette.red[500],
    fontSize: theme.fontSize.sm,
  },
  patch: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.xs,
    fontFamily: theme.fontFamily.mono,
  },
}));
