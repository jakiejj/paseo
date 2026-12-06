// A conflicted file (docs/jj.md, "Conflicts"): one block per side under jj's side label, each with
// "Take this side" (`jj.conflict.resolve`). Anything jj can't take a side for (more than two
// sides) goes to "Resolve in working copy", a new change on top of the conflicted one.

import { useCallback, useMemo, type ReactElement } from "react";
import { useTranslation } from "react-i18next";
import { ScrollView, Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { Button } from "@/components/ui/button";
import { useToast } from "@/contexts/toast-context";
import type { TopicSource } from "@/subscriptions/source";
import { useJjChangeActions, useJjDiff } from "../hooks";
import { toRustCallError } from "../source";
import { MutedSpinner } from "../spinner";

/** jj's `:ours` is the first side, `:theirs` the second. */
const TAKE_BY_SIDE = ["ours", "theirs"] as const;

export interface ConflictTarget {
  changeId: string;
  path: string;
}

interface ConflictViewProps extends ConflictTarget {
  serverId: string;
  source: TopicSource;
  workspaceId: string;
  onClose: () => void;
}

export function ConflictView({
  serverId,
  source,
  workspaceId,
  changeId,
  path,
  onClose,
}: ConflictViewProps): ReactElement {
  const { t } = useTranslation();
  const toast = useToast();
  const input = useMemo(() => ({ change_id: changeId, path }), [changeId, path]);
  const diff = useJjDiff(serverId, source, workspaceId, input);
  const { resolve, create } = useJjChangeActions(source, workspaceId);
  const busy = resolve.isPending || create.isPending;
  const fail = useCallback(
    (error: unknown) =>
      toast.error(t("rustV2.jj.panel.failed", { message: toRustCallError(error).message })),
    [t, toast],
  );

  const take = useCallback(
    (side: TakeSide) =>
      resolve.mutate(
        { change_id: changeId, path, take: side },
        { onSuccess: onClose, onError: fail },
      ),
    [changeId, fail, onClose, path, resolve],
  );
  const resolveInWorkingCopy = useCallback(
    () => create.mutate({ parents: [changeId] }, { onSuccess: onClose, onError: fail }),
    [changeId, create, fail, onClose],
  );

  const rawSides = diff.data?.files.find((file) => file.path === path)?.conflict?.sides ?? null;
  // A side's place is its identity: jj lists them in order, and `:ours`/`:theirs` name positions.
  const sides = useMemo(
    () => rawSides?.map((side, position) => ({ ...side, id: `${position}:${side.label}` })) ?? null,
    [rawSides],
  );
  let body: ReactElement;
  if (diff.isError) {
    body = (
      <Text style={styles.meta}>
        {t("rustV2.jj.diff.loadFailed", { message: toRustCallError(diff.error).message })}
      </Text>
    );
  } else if (!diff.data) {
    body = (
      <View style={styles.loading}>
        <MutedSpinner />
        <Text style={styles.meta}>{t("rustV2.jj.conflict.loading")}</Text>
      </View>
    );
  } else if (!sides || sides.length === 0) {
    body = <Text style={styles.meta}>{t("rustV2.jj.conflict.none")}</Text>;
  } else {
    const canTake = sides.length === TAKE_BY_SIDE.length;
    body = (
      <View style={styles.sides}>
        {canTake ? null : <Text style={styles.meta}>{t("rustV2.jj.conflict.moreSides")}</Text>}
        {sides.map((side, index) => (
          <ConflictSide
            key={side.id}
            index={index}
            label={side.label}
            text={side.text}
            takeAs={canTake ? TAKE_BY_SIDE[index] : undefined}
            busy={busy}
            taking={resolve.isPending && resolve.variables?.take === TAKE_BY_SIDE[index]}
            onTake={take}
          />
        ))}
      </View>
    );
  }

  const header = useMemo(
    () => ({ title: t("rustV2.jj.conflict.title"), subtitle: path }),
    [path, t],
  );
  return (
    <AdaptiveModalSheet visible onClose={onClose} header={header} testID="jj-conflict-view">
      <View style={styles.body}>
        {body}
        <View style={styles.resolveRow}>
          <Text style={styles.meta}>{t("rustV2.jj.conflict.resolveHint")}</Text>
          <Button
            variant="secondary"
            disabled={busy}
            loading={create.isPending}
            onPress={resolveInWorkingCopy}
            testID="jj-conflict-resolve-in-working-copy"
          >
            {t("rustV2.jj.conflict.resolveInWorkingCopy")}
          </Button>
        </View>
      </View>
    </AdaptiveModalSheet>
  );
}

type TakeSide = (typeof TAKE_BY_SIDE)[number];

function ConflictSide({
  index,
  label,
  text,
  takeAs,
  busy,
  taking,
  onTake,
}: {
  index: number;
  label: string;
  text: string;
  takeAs: TakeSide | undefined;
  busy: boolean;
  taking: boolean;
  onTake: (side: TakeSide) => void;
}): ReactElement {
  const { t } = useTranslation();
  const handleTake = useCallback(() => {
    if (takeAs) onTake(takeAs);
  }, [onTake, takeAs]);
  return (
    <View style={styles.side} testID={`jj-conflict-side-${index}`}>
      <View style={styles.sideHeader}>
        <Text style={styles.sideLabel} numberOfLines={1}>
          {label}
        </Text>
        {takeAs ? (
          <Button
            size="sm"
            variant="outline"
            disabled={busy}
            loading={taking}
            onPress={handleTake}
            testID={`jj-conflict-take-${index}`}
          >
            {taking ? t("rustV2.jj.conflict.taking") : t("rustV2.jj.conflict.takeSide")}
          </Button>
        ) : null}
      </View>
      <ScrollView horizontal>
        <Text selectable style={styles.code}>
          {text}
        </Text>
      </ScrollView>
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  body: {
    gap: theme.spacing[4],
  },
  loading: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  meta: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  sides: {
    gap: theme.spacing[3],
  },
  side: {
    gap: theme.spacing[2],
    borderWidth: 1,
    borderColor: theme.colors.border,
    borderRadius: theme.borderRadius.md,
    padding: theme.spacing[3],
  },
  sideHeader: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  sideLabel: {
    flex: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.sm,
    fontWeight: theme.fontWeight.medium,
  },
  code: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.sm,
    fontFamily: theme.fontFamily.mono,
  },
  resolveRow: {
    gap: theme.spacing[2],
    alignItems: "flex-start",
  },
}));
